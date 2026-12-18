//! 非内置复合工具的 OAuth 交接。作用域随受信调用一同持久化，不能由查询者指定。
use super::*;
use parking_lot::Mutex;
use serde_json::json;
use stravia_runtime_contract::hook::{
    PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT, PlatformExecutionPolicy, PlatformTool, PlatformToolError,
    PlatformToolOutput, ToolExecutionContext, ToolId,
};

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
