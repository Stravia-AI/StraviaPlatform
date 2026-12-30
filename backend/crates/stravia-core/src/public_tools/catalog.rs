//! 作用域目录组合与非内置复合工具的 OAuth 交接。作用域随受信调用一同持久化，不能由查询者指定。
use super::*;
use parking_lot::Mutex;
use serde_json::json;
use stravia_runtime_contract::hook::{
    PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT, PlatformExecutionPolicy, PlatformTool, PlatformToolError,
    PlatformToolOutput, ToolExecutionContext, ToolId,
};

pub(crate) struct ContributedCatalog {
    primary: Arc<dyn ToolCatalogProvider>,
    contributors: Vec<Arc<dyn ToolCatalogContributor>>,
}

impl Default for ContributedCatalog {
    fn default() -> Self {
        Self::new(None, Vec::new())
    }
}

impl ContributedCatalog {
    pub(crate) fn new(
        primary: Option<Arc<dyn ToolCatalogProvider>>,
        contributors: Vec<Arc<dyn ToolCatalogContributor>>,
    ) -> Self {
        Self {
            primary: primary.unwrap_or_else(|| Arc::new(BuiltinToolCatalogProvider)),
            contributors,
        }
    }

    fn owner(&self, name: &str, scope: &str) -> Result<Option<usize>, ToolError> {
        if scope != "unified" {
            return Ok(None);
        }
        let mut owners = self
            .contributors
            .iter()
            .enumerate()
            .filter(|(_, c)| c.owns(name));
        let owner = owners.next().map(|(index, _)| index);
        if owners.next().is_some() {
            return Err(catalog_conflict());
        }
        Ok(owner)
    }
}

fn reserved(gateway: &crate::Gateway, name: &str) -> bool {
    name.starts_with("agent_") || gateway.public_tool_registry.tools.contains_key(name)
}

fn catalog_conflict() -> ToolError {
    ToolError::new("tool_catalog_conflict", "Conflicting tool name in catalog")
}

impl ContributedCatalog {
    pub(super) fn exposes_cli_extension(&self, name: &str, scope: &str) -> bool {
        match self.owner(name, scope) {
            Ok(Some(index)) => self.contributors[index].exposes_cli_extension(name),
            Ok(None) => self.primary.exposes_cli_extension(name),
            Err(_) => false,
        }
    }

    pub(super) async fn authorize_scope(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<(), ToolAccessError> {
        self.primary.authorize_scope(gateway, context, scope).await
    }

    pub(super) async fn list_visible_tools(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        let mut tools = self
            .primary
            .list_visible_tools(gateway, context, scope)
            .await?;
        if scope != "unified" || self.contributors.is_empty() {
            return Ok(tools);
        }
        let mut names = std::collections::HashSet::new();
        for tool in &tools {
            if self.owner(&tool.exposed_name, scope)?.is_some() {
                return Err(catalog_conflict());
            }
        }
        for (index, contributor) in self.contributors.iter().enumerate() {
            for tool in contributor.list_visible_tools(gateway, context).await? {
                let name = &tool.exposed_name;
                if self.owner(name, scope)? != Some(index)
                    || reserved(gateway, name)
                    || !names.insert(name.clone())
                {
                    return Err(catalog_conflict());
                }
                tools.push(tool);
            }
        }
        Ok(tools)
    }

    // Key 可以跳过发现。仅复验目标名称，主目录无法确认是否重名时仍须拒绝执行。
    async fn check_contribution(
        &self,
        gateway: &crate::Gateway,
        name: &str,
        context: &ToolContext,
        scope: &str,
        index: usize,
    ) -> Result<(), ToolError> {
        if reserved(gateway, name)
            || self
                .primary
                .list_visible_tools(gateway, context, scope)
                .await?
                .iter()
                .any(|tool| tool.exposed_name == name)
        {
            return Err(catalog_conflict());
        }
        let contributor = &self.contributors[index];
        if matches!(context.subject, ToolSubject::Cli { .. })
            && !contributor.exposes_cli_extension(name)
        {
            return Err(ToolError::new("tool_not_found", "Unknown tool"));
        }
        let tools = contributor.list_visible_tools(gateway, context).await?;
        match tools
            .iter()
            .filter(|tool| tool.exposed_name == name)
            .count()
        {
            0 => Err(ToolError::new("tool_not_found", "Unknown tool")),
            1 => Ok(()),
            _ => Err(catalog_conflict()),
        }
    }

    pub(super) async fn call_visible_tool(
        &self,
        gateway: &crate::Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        scope: &str,
    ) -> Result<ToolOutput, ToolError> {
        let Some(index) = self.owner(name, scope)? else {
            return self
                .primary
                .call_visible_tool(gateway, name, arguments, context, scope)
                .await;
        };
        self.check_contribution(gateway, name, context, scope, index)
            .await?;
        self.contributors[index]
            .call_visible_tool(gateway, name, arguments, context)
            .await
    }
}

pub(crate) fn is_catalog_call(name: &str) -> bool {
    !matches!(
        name,
        read::TOOL_NAME | crate::media_generation::platform::TOOL_NAME
    )
}

// 只封装交付给调用者的两个字段，不把平台工具 metadata 当成公开结果。
fn encode_result(result: ToolOutput) -> PlatformToolOutput {
    let mut record = serde_json::Map::new();
    record.insert("structured_content".into(), result.structured_content);
    record.insert("content".into(), Value::Array(result.content));
    let mut output = PlatformToolOutput::ok(Value::Object(record));
    output.is_error = result.is_error;
    output
}

/// 解包本版目录执行的结果；执行器自行产生的交接引用、中断或错误没有展示块。
pub(crate) fn decode_result(mut value: Value) -> (Value, Vec<Value>) {
    if let Value::Object(record) = &mut value
        && let Some(structured) = record.remove("structured_content")
        && let Some(Value::Array(content)) = record.remove("content")
    {
        return (structured, content);
    }
    (value, Vec::new())
}

struct CatalogCall {
    gateway: crate::Gateway,
    scope: String,
    name: String,
    // 保留快速失败的 HTTP 错误分类；交接后只持久化可公开的错误码。
    failure: Mutex<Option<ToolError>>,
}

#[async_trait]
impl PlatformTool for CatalogCall {
    fn id(&self) -> ToolId {
        ToolId::new(format!("cli:{}", self.name))
    }

    fn external_name(&self) -> &str {
        &self.name
    }

    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }

    fn execution_policy(&self, _: &Value) -> PlatformExecutionPolicy {
        PlatformExecutionPolicy::Bounded
    }

    async fn execute(
        &self,
        mut input: Value,
        execution: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        let (user, project) = execution
            .principal
            .cli_identity()
            .ok_or_else(|| PlatformToolError::new("CLI authorization required"))?;
        let mut context = ToolContext::cli(user.into(), project.into());
        context.request_cancellation = Some(execution.cancellation);
        let provider = &self.gateway.tool_catalog_provider;
        let result = match provider
            .authorize_scope(&self.gateway, &context, &self.scope)
            .await
        {
            Ok(()) => {
                provider
                    .call_visible_tool(
                        &self.gateway,
                        &self.name,
                        input["arguments"].take(),
                        &context,
                        &self.scope,
                    )
                    .await
            }
            Err(_) => Err(ToolError::new(
                "authorization_failed",
                "Tool authorization failed",
            )),
        };
        Ok(match result {
            Ok(result) => encode_result(result),
            Err(error) => {
                let code = error.code;
                *self.failure.lock() = Some(error);
                PlatformToolOutput::error(
                    json!({"error":{"code":code,"message":"Tool execution failed"}}),
                )
            }
        })
    }
}

impl AuthorizedTools {
    // CLI 在根准入或文件收存前检查可见性；交接执行时仍须再次复验。
    pub(super) async fn check_cli_visibility(&self, name: &str) -> Result<(), ToolError> {
        let catalog = &self.gateway.tool_catalog_provider;
        if let Some(index) = catalog.owner(name, &self.scope)? {
            return catalog
                .check_contribution(&self.gateway, name, &self.context, &self.scope, index)
                .await;
        }
        if catalog
            .primary
            .list_visible_tools(&self.gateway, &self.context, &self.scope)
            .await?
            .iter()
            .any(|tool| tool.exposed_name == name && self.subject_exposes(name))
        {
            Ok(())
        } else {
            Err(ToolError::new("tool_not_found", "Unknown tool"))
        }
    }

    pub(super) async fn call_catalog(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let tool = Arc::new(CatalogCall {
            gateway: self.gateway.background_clone(),
            name: name.into(),
            scope: self.scope.clone(),
            failure: Mutex::default(),
        });
        let mut input = serde_json::Map::new();
        input.insert("scope".into(), Value::String(self.scope.clone()));
        // 版本标志来自受信的调用封装，旧工具即使输出同名字段也不能被误解包。
        input.insert("result_envelope".into(), Value::Bool(true));
        input.insert("arguments".into(), arguments);
        let result = self
            .gateway
            .dispatch_public_platform_tool(
                tool.clone(),
                Value::Object(input),
                context,
                PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT,
            )
            .await?;
        if result.is_error
            && let Some(error) = tool.failure.lock().take()
        {
            return Err(error);
        }
        let (value, _) = crate::hook::tool::blocks_to_value(result.content)
            .map_err(|error| ToolError::new("result_encoding_failed", error.message))?;
        let (structured_content, content) = decode_result(value);
        Ok(ToolOutput {
            structured_content,
            is_error: result.is_error,
            content,
        })
    }
}
