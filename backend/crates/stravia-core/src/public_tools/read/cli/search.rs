//! 搜索只接受项目有效的绑定；借用公开工具执行器，继承入口的准入、Run 与取消信号。
use super::*;

impl ReadTool {
    pub(super) async fn cli_search_enabled(
        &self,
        config: &stravia_web_search::WebSearchConfig,
    ) -> bool {
        let host = crate::web_search::host::SearchHost(self.gateway.clone());
        host.runner_ready().await
            && crate::web_search::has_valid_binding(&self.gateway, config)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "Web Search binding unavailable");
                    false
                })
    }

    pub(super) async fn cli_search(
        &self,
        arguments: Value,
        context: &ToolContext,
        source: Option<SearchSourcePath>,
    ) -> Result<ToolOutput, ToolError> {
        let principal = context.execution_principal();
        let (user, project) = principal.cli_identity().ok_or_else(denied)?;
        if !context.read_scope.query() {
            return Err(denied());
        }
        let (_, scope) = self.cli_web_scope(user, project, WebAccess::Search).await?;
        if !scope.query() {
            return Err(denied());
        }
        if let Some(source) = source {
            if !scope.fetch() || !context.read_scope.fetch() {
                return Err(denied());
            }
            if source.options.download || source.options.question.is_some() {
                return Err(invalid());
            }
            // 有宿主策略时先校验原主体的来源 URL。执行器仍接收原参数，不把 URL 重新解析成文件引用。
            if self.gateway.public_read_fetch_policy_hook().is_some() {
                let cancellation = context
                    .execution()
                    .map(|(token, _)| token)
                    .or_else(|| context.request_cancellation())
                    .unwrap_or_default();
                let Ok(url) = self
                    .search_source_url(&source, &principal, &cancellation)
                    .await
                else {
                    return Ok(ToolOutput::execution_error(json!({"error":{
                        "code":"source_unavailable", "message":"Search source unavailable"
                    }})));
                };
                self.cli_fetch_policy(&url, user, context).await?;
            }
        }
        self.cli_platform_read(arguments, context).await
    }
}
