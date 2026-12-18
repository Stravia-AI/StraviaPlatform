//! CLI 交接和查询共用公开工具执行器。查询只有读取权，不创建 Marker 或取得原执行的取消权。
use super::*;
use stravia_web_access_contract::read_path::ToolExecutionPath;

pub(super) const DESCRIPTION: &str = "Long-running tools return stravia://tool-executions/<id>. Read that path with optional body.wait (non-negative seconds; omit for an immediate status). This never restarts the tool. Check status: pending, running, completed (result), failed or interrupted (error).";

impl ReadTool {
    pub(super) async fn query_cli_task(
        &self,
        task: ToolExecutionPath,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let principal = context.execution_principal();
        let cancellation = context
            .execution()
            .map(|(token, _)| token)
            .or_else(|| context.request_cancellation())
            .unwrap_or_default();
        let result = self
            .gateway
            .query_tool_execution(
                &principal,
                &task.id,
                Duration::from_secs(task.wait_seconds),
                &cancellation,
            )
            .await;
        Ok(match result {
            Ok(snapshot) => {
                self.authorize_task_result(&principal, snapshot.origin, Some(context))
                    .await?;
                ToolOutput::success_with_content(snapshot.value, snapshot.content)
            }
            Err(_) if cancellation.is_cancelled() => ToolOutput::execution_error(json!({
                "error":{"code":"cancelled", "message":"Tool execution query cancelled"}
            })),
            Err(_) => ToolOutput::execution_error(json!({
                "error":{"code":"execution_unavailable", "message":"Tool execution is unavailable"}
            })),
        })
    }
}
