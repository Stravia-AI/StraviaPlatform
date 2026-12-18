//! CLI 不借用模型密钥；项目授权由入口逐次核对，正文仅由 Observation 生成。
use super::*;
use stravia_web_access_contract::read_path::HistoryPath;

impl ReadTool {
    pub(super) async fn cli_history(
        &self,
        context: &ToolContext,
        path: HistoryPath,
    ) -> Result<ToolOutput, ToolError> {
        if !context.cli_history {
            return Err(ToolError::new(
                "authorization_failed",
                "History access denied",
            ));
        }
        let cancellation = context
            .execution()
            .map(|(token, _)| token)
            .unwrap_or_default();
        let principal = context.execution_principal();
        let read = crate::history_recall::read(
            &self.gateway.observation,
            &*self.gateway.redaction.mappings,
            self.gateway.retention(),
            &principal,
            &context.project_id,
            path,
            None,
        );
        Ok(
            match before_execution(&cancellation, read)
                .await
                .and_then(std::convert::identity)
            {
                Ok(page) => ToolOutput::success(page),
                Err(error) => ToolOutput::execution_error(json!({"error":{
                    "code":"history_unavailable", "message":error.message
                }})),
            },
        )
    }
}
