//! CLI 不借用模型密钥；项目授权由入口逐次核对，正文仅由 Observation 生成。
use super::*;
use crate::history_recall::CLI_INVALID_PAGE;
use stravia_web_access_contract::read_path::HistoryPath;

fn history_error(message: &str) -> ToolOutput {
    ToolOutput::execution_error(json!({"error":{
        "code":"history_unavailable", "message":message
    }}))
}

impl ReadTool {
    pub(super) async fn cli_history(
        &self,
        context: &ToolContext,
        mut path: HistoryPath,
    ) -> Result<ToolOutput, ToolError> {
        let cancellation = context
            .execution()
            .map(|(token, _)| token)
            .or_else(|| context.request_cancellation())
            .unwrap_or_default();
        let principal = context.execution_principal();
        let owner = principal.cli_identity().ok_or_else(denied)?;
        let Some(page) = self.gateway.cli_history_cursors.open(
            owner,
            &mut path,
            chrono::Utc::now().timestamp_millis(),
            self.gateway.retention(),
        ) else {
            return Ok(history_error(CLI_INVALID_PAGE));
        };
        let read = crate::history_recall::read_cli(
            &self.gateway.observation,
            &*self.gateway.redaction.mappings,
            self.gateway.retention(),
            &principal,
            path,
            |address, position| page.seal(address, position),
        );
        Ok(
            match before_execution(&cancellation, read)
                .await
                .and_then(std::convert::identity)
            {
                Ok(output) => ToolOutput::success(output),
                Err(error) => history_error(&error.message),
            },
        )
    }
}
