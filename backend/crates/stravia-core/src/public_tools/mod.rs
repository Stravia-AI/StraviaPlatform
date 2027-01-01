use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use stravia_runtime_contract::{
    CancellationToken,
    artifact::{ArtifactByteStream, ArtifactRef},
    hook::{GenerateExposureScope, ReadExposureScope},
};

mod accounting;
pub use accounting::CliToolKey;
pub(crate) mod bridge;
pub(crate) mod catalog;
mod files;
pub(crate) mod history_cursor;
pub use files::ToolFile;
#[cfg(any(test, feature = "test-support"))]
pub mod read;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod read;
pub mod skills;

/// 仅供实例内部签发 CLI 历史分页；普通设置接口不得读写该项。
pub const CLI_HISTORY_CURSOR_KEY_SETTING: &str = "cli_history_cursor_signing_key";

const TOOL_DEADLINE: Duration = Duration::from_secs(60);

/// 已通过入口鉴权的工具调用主体。入口校验凭据，不接收客户端自报的身份。
#[derive(Clone)]
pub struct ToolContext {
    pub subject: ToolSubject,
    pub project_id: String,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) read_scope: ReadExposureScope,
    read_disabled: bool,
    cli_history: bool,
    oauth_skill_access: skills::OAuthSkillAccess,
    task_queries_disabled: bool,
    pub(crate) generate_scope: GenerateExposureScope,
    execution: Option<CallExecution>,
    request_cancellation: Option<stravia_runtime_contract::CancellationToken>,
    // ReadTool 在注册表构造前创建，只有入口持有包含所有宿主工具的完整目录。
    result_gateway: Option<Arc<crate::Gateway>>,
    // 具体工具分支完成权限检查后才接管本次入口观测和窗口策略。
    cli_admission: Option<Arc<parking_lot::Mutex<Option<accounting::CliAdmission>>>>,
    pub(crate) result_only: bool,
}

/// 工具入口身份。CLI 用户不得作为推理 Key；数据隔离还须绑定当前项目。
#[derive(Clone)]
pub enum ToolSubject {
    ApiKey(stravia_runtime_contract::Principal),
    Cli { user_id: String },
}

#[derive(Clone)]
struct CallExecution {
    cancellation: stravia_runtime_contract::CancellationToken,
    deadline: std::time::Instant,
}

impl ToolContext {
    /// 为已认证的 Key 创建默认项目上下文，非默认项目须调用 `with_project_id`。
    pub fn new(api_key_id: String) -> Self {
        Self {
            oauth_skill_access: Default::default(),
            subject: ToolSubject::ApiKey(stravia_runtime_contract::Principal::new(api_key_id)),
            project_id: crate::db::models::DEFAULT_PROJECT_ID.to_owned(),
            tool_call_id: None,
            read_scope: ReadExposureScope::FULL,
            read_disabled: false,
            cli_history: false,
            task_queries_disabled: false,
            generate_scope: GenerateExposureScope::FULL,
            execution: None,
            request_cancellation: None,
            result_gateway: None,
            cli_admission: None,
            result_only: false,
        }
    }

    /// 只供宿主在 OAuth 验证及项目授权后调用；不接收客户端提供的用户 ID。
    pub fn cli(user_id: String, project_id: String) -> Self {
        Self {
            subject: ToolSubject::Cli { user_id },
            oauth_skill_access: Default::default(),
            project_id,
            tool_call_id: None,
            read_scope: ReadExposureScope::FULL,
            read_disabled: false,
            cli_history: false,
            task_queries_disabled: false,
            generate_scope: GenerateExposureScope::FULL,
            execution: None,
            request_cancellation: None,
            result_gateway: None,
            cli_admission: None,
            result_only: false,
        }
    }

    /// 本次 CLI 请求禁用整个读取工具，依赖它取件或等待的其他命令也不能提供这些选项。
    pub fn without_read(mut self) -> Self {
        self.read_disabled = true;
        self
    }

    /// 仅收窄本次 CLI 目录、网页读取和网页快照续读，不改变项目策略或既有任务的查询权限。
    pub fn without_web_fetch(mut self) -> Self {
        self.read_scope = self.read_scope.intersection(
            ReadExposureScope::branches(true, false, true, true)
                .with_history()
                .with_skills(),
        );
        self
    }

    /// 仅收窄本次 CLI 请求的搜索、来源和报告续读；不禁用直接网页读取或媒体追问。
    pub fn without_search(mut self) -> Self {
        self.read_scope = self.read_scope.intersection(
            ReadExposureScope::branches(false, true, true, true)
                .with_history()
                .with_skills(),
        );
        self
    }

    /// 宿主对本次 OAuth 请求核准了当前项目的对话正文读取权限。默认不授予。
    pub fn with_cli_history(mut self) -> Self {
        self.cli_history = true;
        self
    }

    /// 仅关闭本次 CLI 目录与调用的任务查询；不改变新执行的交接或已交付任务的保留期。
    pub fn without_task_queries(mut self) -> Self {
        self.task_queries_disabled = true;
        self
    }

    /// 仅收窄本次目录和新生成请求，不改变已交付文件及任务的归属和读取权限。
    pub fn without_generation(
        mut self,
        kind: crate::media_generation::MediaGenerationKind,
    ) -> Self {
        use crate::media_generation::MediaGenerationKind;
        match kind {
            MediaGenerationKind::Image => self.generate_scope.image = false,
            MediaGenerationKind::Speech => self.generate_scope.speech = false,
        }
        self
    }

    pub(crate) fn tool_root(&self) -> crate::rpm::RootRequest {
        let root = crate::rpm::RootRequest::default();
        if let ToolSubject::ApiKey(principal) = &self.subject
            && let Some(key) = principal.api_key_id()
        {
            root.bind_key_project(key, &self.project_id);
        }
        root
    }

    /// 仅从已授权工具上下文构造执行主体，不从私有数据引用推断权限。
    pub fn execution_principal(&self) -> stravia_runtime_contract::Principal {
        match &self.subject {
            ToolSubject::ApiKey(key) => key.clone(),
            ToolSubject::Cli { user_id } => {
                stravia_runtime_contract::Principal::cli(user_id.clone(), self.project_id.clone())
            }
        }
    }

    /// 仅允许已认证的 API Key 进入密钥专属分支。
    pub fn key_principal(&self) -> Result<&stravia_runtime_contract::Principal, ToolError> {
        match &self.subject {
            ToolSubject::ApiKey(key) if key.api_key_id().is_some() => Ok(key),
            _ => Err(ToolError::new("authorization_failed", "API key required")),
        }
    }

    /// 仅供 OAuth 入口绑定当前项目的可信授权快照。
    pub fn with_oauth_skill_access(mut self, access: skills::OAuthSkillAccess) -> Self {
        if matches!(self.subject, ToolSubject::Cli { .. }) {
            self.oauth_skill_access = access;
        }
        self
    }

    fn skill_access(&self) -> skills::SkillCallerAccess<'_> {
        match self.subject {
            ToolSubject::ApiKey(_) => skills::SkillCallerAccess::ApiKey,
            ToolSubject::Cli { .. } => skills::SkillCallerAccess::OAuth(&self.oauth_skill_access),
        }
    }

    /// 绑定本次认证得到的项目，不改变 Key 的数据隔离身份。
    pub fn with_project_id(mut self, project_id: String) -> Self {
        self.cli_history = false;
        self.oauth_skill_access = Default::default();
        self.project_id = project_id;
        self
    }

    /// 返回入口取消信号；没有外层请求时为空。
    pub fn request_cancellation(&self) -> Option<stravia_runtime_contract::CancellationToken> {
        self.request_cancellation.clone()
    }

    pub(crate) fn with_execution(
        api_key_id: String,
        cancellation: stravia_runtime_contract::CancellationToken,
        deadline: std::time::Instant,
    ) -> Self {
        Self {
            subject: ToolSubject::ApiKey(stravia_runtime_contract::Principal::new(api_key_id)),
            project_id: crate::db::models::DEFAULT_PROJECT_ID.to_owned(),
            tool_call_id: None,
            read_scope: ReadExposureScope::FULL,
            read_disabled: false,
            cli_history: false,
            task_queries_disabled: false,
            generate_scope: GenerateExposureScope::FULL,
            oauth_skill_access: Default::default(),
            execution: Some(CallExecution {
                cancellation,
                deadline,
            }),
            request_cancellation: None,
            result_gateway: None,
            cli_admission: None,
            result_only: false,
        }
    }

    pub(crate) fn for_call(
        &self,
        cancellation: stravia_runtime_contract::CancellationToken,
        deadline: std::time::Instant,
    ) -> Self {
        Self {
            execution: Some(CallExecution {
                cancellation,
                deadline,
            }),
            request_cancellation: None,
            ..self.clone()
        }
    }

    pub(crate) fn execution(
        &self,
    ) -> Option<(
        stravia_runtime_contract::CancellationToken,
        std::time::Instant,
    )> {
        self.execution
            .as_ref()
            .map(|execution| (execution.cancellation.clone(), execution.deadline))
    }
}

/// 目录或调度失败；与已执行工具返回的业务失败分开交付。
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    /// CLI 目录和调度错误的交付状态；已交付的工具业务错误仍使用成功信封。
    /// 调度取消不是客户端断连，沿用 CLI 的服务不可用状态。
    pub fn cli_status(&self) -> http::StatusCode {
        use http::StatusCode;
        match self.code {
            "unauthorized" => StatusCode::UNAUTHORIZED,
            "authorization_failed" | "tool_unavailable" => StatusCode::FORBIDDEN,
            "tool_not_found" => StatusCode::NOT_FOUND,
            "invalid_input" => StatusCode::BAD_REQUEST,
            "api_key_spend_limit"
            | "api_key_rpm_limit"
            | "user_spend_limit"
            | "project_spend_limit"
            | "user_rpm_limit"
            | "project_rpm_limit" => StatusCode::TOO_MANY_REQUESTS,
            "timeout" => StatusCode::GATEWAY_TIMEOUT,
            code => crate::instance_window::WindowError::status_for_code(code)
                .unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    /// 用稳定错误码与可向调用者展示的消息构造错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// 实际交付的结构化结果（可能是后台引用）和可选的展示块；展示块不参与授权。
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub structured_content: Value,
    pub is_error: bool,
    pub content: Vec<Value>,
}

impl ToolOutput {
    /// 交付成功结果或后台查询引用。
    pub fn success(structured_content: Value) -> Self {
        Self {
            structured_content,
            content: Vec::new(),
            is_error: false,
        }
    }

    /// 交付工具业务失败，保留结构化错误详情。
    pub fn execution_error(structured_content: Value) -> Self {
        Self {
            structured_content,
            is_error: true,
            content: Vec::new(),
        }
    }

    /// 同时交付结构化结果与展示块，展示块由各传输适配器验证和编码。
    pub fn success_with_content(structured_content: Value, content: Vec<Value>) -> Self {
        Self {
            structured_content,
            is_error: false,
            content,
        }
    }
}

/// 公开工具扩展。发现和执行均按当前主体检查可用性；工具负责按最新策略验证具体参数。
#[async_trait]
pub trait PublicTool: Send + Sync + 'static {
    fn name(&self) -> &str;
    /// 静态注册项是否显式接入 CLI；默认不继承 API Key 工具权限。
    /// 返回 true 仍需通过目录策略、`available` 和调用时参数校验。
    fn supports_cli(&self) -> bool {
        false
    }
    fn description(&self) -> Option<&str> {
        None
    }
    async fn description_for(&self, _context: &ToolContext) -> Option<String> {
        self.description().map(str::to_owned)
    }
    fn input_schema(&self) -> Value;
    async fn input_schema_for(&self, _context: &ToolContext) -> Value {
        self.input_schema()
    }
    /// Resolves description and schemas together so a tool can share one scoped snapshot.
    async fn resolve_metadata(&self, context: &ToolContext) -> Result<ResolvedTool, ToolError> {
        Ok(ResolvedTool {
            timeout_hint_secs: None,
            exposed_name: self.name().to_owned(),
            description: self.description_for(context).await,
            input_schema: self.input_schema_for(context).await,
            output_schema: self.output_schema(),
        })
    }
    fn deadline(&self) -> Duration {
        TOOL_DEADLINE
    }
    fn output_schema(&self) -> Option<Value> {
        None
    }
    fn await_cancellation_cleanup(&self) -> bool {
        false
    }
    /// Whether the underlying platform capability backing this built-in tool is currently
    /// configured and enabled at the platform level (independent of any single API key's scope).
    async fn platform_capability_available(&self) -> bool {
        true
    }
    /// Whether the underlying platform capability is configured and enabled for `project_id`
    /// after applying project-level feature overrides.
    async fn platform_capability_available_for_project(&self, project_id: &str) -> bool {
        let _ = project_id;
        self.platform_capability_available().await
    }
    async fn available(&self, context: &ToolContext) -> Result<bool, ToolError>;
    async fn call(&self, arguments: Value, context: &ToolContext) -> Result<ToolOutput, ToolError>;
}

/// 启动时注册的公开工具；可见性和参数由各次请求实时决定。
#[derive(Clone, Default)]
pub struct PublicToolRegistry {
    tools: Arc<HashMap<String, Arc<dyn PublicTool>>>,
}

impl PublicToolRegistry {
    /// 校验唯一名称和对象 schema；配置有误时阻止注册。
    pub fn new(tools: Vec<Arc<dyn PublicTool>>) -> anyhow::Result<Self> {
        let mut registered = HashMap::with_capacity(tools.len());
        for tool in tools {
            let raw_name = tool.name();
            let name = raw_name.trim();
            if name.is_empty() {
                anyhow::bail!("public tool name cannot be empty");
            }
            if name != raw_name {
                anyhow::bail!("public tool name cannot have surrounding whitespace: {raw_name}");
            }
            if !tool.input_schema().is_object() {
                anyhow::bail!("public tool input schema must be an object: {name}");
            }
            if tool
                .output_schema()
                .is_some_and(|schema| !schema.is_object())
            {
                anyhow::bail!("public tool output schema must be an object: {name}");
            }
            let name = name.to_owned();
            if registered.insert(name.clone(), tool).is_some() {
                anyhow::bail!("duplicate public tool name: {name}");
            }
        }
        Ok(Self {
            tools: Arc::new(registered),
        })
    }

    /// 返回按名称排序的全部注册项，不代表任何主体的授权。
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    /// 返回宿主编排用的静态注册项；对外发现必须经过目录授权。
    pub fn internal_tools(&self) -> Vec<Arc<dyn PublicTool>> {
        let mut names: Vec<&String> = self.tools.keys().collect();
        names.sort_unstable();
        names
            .into_iter()
            .map(|name| Arc::clone(&self.tools[name]))
            .collect()
    }

    /// 并发检查可见性，未通过、检查失败或超时的工具不对外展示。
    pub async fn available(&self, context: &ToolContext) -> Vec<Arc<dyn PublicTool>> {
        let deadline = tokio::time::Instant::now() + TOOL_DEADLINE;
        let mut names: Vec<&String> = self.tools.keys().collect();
        names.sort_unstable();

        let mut checks = FuturesUnordered::new();
        for (index, name) in names.into_iter().enumerate() {
            let tool = Arc::clone(&self.tools[name]);
            checks.push(async move {
                let available = tool.available(context).await;
                (index, tool, available)
            });
        }

        let mut available_tools = Vec::with_capacity(checks.len());
        while !checks.is_empty() {
            match tokio::time::timeout_at(deadline, checks.next()).await {
                Ok(Some((index, tool, Ok(true)))) => available_tools.push((index, tool)),
                Ok(Some((_, _, Ok(false)))) => {}
                Ok(Some((_, tool, Err(error)))) => tracing::warn!(
                    tool = tool.name(),
                    error_code = error.code,
                    "public tool availability could not be resolved"
                ),
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!("public tool listing exceeded the availability deadline");
                    break;
                }
            }
        }
        available_tools.sort_unstable_by_key(|(index, _)| *index);
        available_tools.into_iter().map(|(_, tool)| tool).collect()
    }

    /// 重新验证工具可用性并执行，保留调用方取消与工具截止时间；调度失败返回稳定错误码。
    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let accepted = tokio::time::Instant::now();
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| ToolError::new("tool_not_found", format!("unknown tool: {name}")))?;
        let tool_deadline =
            if matches!(context.subject, ToolSubject::Cli { .. }) && name.starts_with("agent_") {
                stravia_runtime_contract::hook::PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT
            } else {
                tool.deadline()
            };
        let deadline = tokio::time::Instant::now() + tool_deadline;
        let deadline = context
            .execution
            .as_ref()
            .map(|execution| deadline.min(execution.deadline.into()))
            .unwrap_or(deadline);
        let available = tokio::time::timeout_at(deadline, tool.available(context))
            .await
            .map_err(|_| {
                ToolError::new(
                    "timeout",
                    format!(
                        "tool exceeded the {} second deadline",
                        tool_deadline.as_secs()
                    ),
                )
            })??;
        if !available {
            return Err(ToolError::new(
                "tool_unavailable",
                format!("tool is not available: {name}"),
            ));
        }
        let cancellation = context
            .execution
            .as_ref()
            .map(|execution| execution.cancellation.child_token())
            .or_else(|| context.request_cancellation.clone())
            .unwrap_or_default();
        let call_context = context.for_call(cancellation.clone(), deadline.into_std());
        let mut call = Box::pin(crate::tool_execution::scope_execution(
            accepted,
            deadline.into_std(),
            tool.call(arguments, &call_context),
        ));
        tokio::select! {
            biased;
            result = &mut call => result,
            _ = cancellation.cancelled() => {
                if tool.await_cancellation_cleanup() {
                    return call.await;
                }
                Err(ToolError::new("cancelled", "tool request cancelled"))
            }
            _ = tokio::time::sleep_until(deadline) => {
                cancellation.cancel();
                if tool.await_cancellation_cleanup()
                    && let Ok(output) = call.await
                    && !output.is_error
                {
                    return Ok(output);
                }
                Err(ToolError::new(
                    "timeout",
                    format!(
                        "tool exceeded the {} second deadline",
                        tool_deadline.as_secs()
                    ),
                ))
            }
        }
    }
}

/// 同一授权作用域内的动态描述及参数、结果约束，不能用作后续调用凭据。
#[derive(Debug, Clone)]
pub struct ResolvedTool {
    /// CLI 单次调用的建议超时；未声明时沿用客户端默认值。
    pub timeout_hint_secs: Option<u64>,
    pub exposed_name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

/// 入口负责把作用域错误映射到各自的协议状态。
#[derive(Debug)]
pub enum ToolAccessError {
    NotFound(String),
    Forbidden { code: &'static str, message: String },
    Internal(String),
}

/// 宿主工具目录。作用域由宿主解释，不依赖任何传输的路径、握手或会话。
#[async_trait]
pub trait ToolCatalogProvider: Send + Sync + 'static {
    /// 显式选择允许进入 OAuth 目录的扩展名或命名空间，默认不沿用 Key 授权。
    /// 不得覆盖内置工具和 Agent。此声明不授予访问权；发现和调用仍须按主体、
    /// 项目和作用域实时校验，调用还须在产生副作用前按最新契约验证参数。
    fn exposes_cli_extension(&self, _name: &str) -> bool {
        false
    }

    /// 验证已认证主体对作用域的访问权限。拒绝时不得进入发现与调用。
    async fn authorize_scope(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<(), ToolAccessError>;

    /// 只返回当前作用域内可见的工具及实时参数约束。
    async fn list_visible_tools(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
        scope: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError>;

    /// 按本次调用重新解析可见性和权限，不信任先前的发现结果。
    async fn call_visible_tool(
        &self,
        gateway: &crate::Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        scope: &str,
    ) -> Result<ToolOutput, ToolError>;
}

/// 向 `unified` 目录增量提供工具。作用域由主目录授权；名称须独占且不能覆盖内置工具。
/// 发现和调用必须各自按当次主体、项目复验权限，调用还须在产生副作用前验证参数。
#[async_trait]
pub trait ToolCatalogContributor: Send + Sync + 'static {
    /// 声明固定的工具名或命名空间，不随当前可见性变化。
    fn owns(&self, name: &str) -> bool;

    /// 与主目录一样，默认不对 CLI 开放。
    fn exposes_cli_extension(&self, _name: &str) -> bool {
        false
    }

    async fn list_visible_tools(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
    ) -> Result<Vec<ResolvedTool>, ToolError>;

    async fn call_visible_tool(
        &self,
        gateway: &crate::Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError>;
}

pub(crate) use catalog::ContributedCatalog;

/// 社区版仅在统一作用域提供已注册工具。
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinToolCatalogProvider;

#[async_trait]
impl ToolCatalogProvider for BuiltinToolCatalogProvider {
    async fn authorize_scope(
        &self,
        _gateway: &crate::Gateway,
        _context: &ToolContext,
        scope: &str,
    ) -> Result<(), ToolAccessError> {
        if scope != "unified" {
            return Err(ToolAccessError::NotFound(format!(
                "Unknown tool scope: {scope}"
            )));
        }
        Ok(())
    }

    async fn list_visible_tools(
        &self,
        gateway: &crate::Gateway,
        context: &ToolContext,
        _scope: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        let available = gateway.public_tool_registry.available(context).await;
        let mut resolved = Vec::with_capacity(available.len());
        for tool in available {
            resolved.push(tool.resolve_metadata(context).await?);
        }
        Ok(resolved)
    }

    async fn call_visible_tool(
        &self,
        gateway: &crate::Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        _scope: &str,
    ) -> Result<ToolOutput, ToolError> {
        gateway
            .public_tool_registry
            .call(name, arguments, context)
            .await
    }
}

/// 单次入口请求授权后的目录，绑定原 Gateway、主体与作用域。不得跨请求缓存。
#[derive(Clone)]
pub struct AuthorizedTools {
    gateway: crate::Gateway,
    context: ToolContext,
    scope: String,
}

impl crate::Gateway {
    /// 为已认证的主体授权一次目录操作。宿主可拒绝未知或未授权的作用域。
    pub async fn authorize_tools(
        &self,
        context: ToolContext,
        scope: &str,
    ) -> Result<AuthorizedTools, ToolAccessError> {
        self.tool_catalog_provider
            .authorize_scope(self, &context, scope)
            .await?;
        Ok(AuthorizedTools {
            gateway: self.clone(),
            context,
            scope: scope.to_owned(),
        })
    }
}

impl AuthorizedTools {
    // 宿主工具未必依赖内置能力，因此不能只靠各工具自身的门禁检查撤权或改绑。
    async fn check_principal(&self) -> Result<(), ToolError> {
        let ToolSubject::ApiKey(principal) = &self.context.subject else {
            // CLI 没有 Key；项目状态和具体能力由工具按本次请求重新验证。
            return Ok(());
        };
        let project = crate::proxy::security::Security::new(self.gateway.storage.auth())
            .authorized_tool_project(principal)
            .await;
        if project.is_ok_and(|project| project == self.context.project_id) {
            Ok(())
        } else {
            Err(ToolError::new(
                "authorization_failed",
                "Tool authorization failed",
            ))
        }
    }

    /// 返回已获授权的作用域标识，用于请求观测。
    pub fn scope(&self) -> &str {
        &self.scope
    }

    fn subject_exposes(&self, name: &str) -> bool {
        if self.context.read_disabled && name == read::TOOL_NAME {
            return false;
        }
        // Key 的工具范围由宿主按主体和作用域解析，不套用 OAuth 专属的扩展白名单。
        if matches!(self.context.subject, ToolSubject::ApiKey(_)) {
            return true;
        }
        let extension = catalog::is_catalog_call(name);
        if let Some(tool) = self.gateway.public_tool_registry.tools.get(name) {
            return !extension || tool.supports_cli();
        }
        extension
            && !name.starts_with("agent_")
            && self
                .gateway
                .tool_catalog_provider
                .exposes_cli_extension(name, &self.scope)
    }

    /// 在同一作用域重新发现可见工具。解析失败时不交付不完整的参数约束。
    pub async fn list(&self) -> Result<Vec<ResolvedTool>, ToolError> {
        self.check_principal().await?;
        let mut tools = self
            .gateway
            .tool_catalog_provider
            .list_visible_tools(&self.gateway, &self.context, &self.scope)
            .await?;
        tools.retain(|tool| self.subject_exposes(&tool.exposed_name));
        Ok(tools)
    }

    /// 隐藏轮次和后台执行共用一个根请求。CLI 在此准入新执行；Key 由各自入口准入。
    /// 返回本次交付或调度错误，不重试。取消不接管已经完成后台交接的执行。
    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.call_with_files(name, arguments, None, cancellation)
            .await
            .map(|(output, _)| output)
    }

    /// 与 `call` 共用准入、调度和取消。按声明顺序消费显式文件原始流，
    /// 调用方负责在 EOF 前复验入口授权。收存失败不执行，成功交付时附上同序源资产。
    pub async fn call_with_files(
        &self,
        name: &str,
        arguments: Value,
        files: Option<(Vec<ToolFile>, ArtifactByteStream)>,
        cancellation: CancellationToken,
    ) -> Result<(ToolOutput, Vec<ArtifactRef>), ToolError> {
        self.check_principal().await?;
        let mut context = self.context.clone();
        if !self.subject_exposes(name) {
            return Err(ToolError::new("tool_not_found", "Unknown tool"));
        }
        if matches!(context.subject, ToolSubject::Cli { .. }) {
            // 可见性须按请求的生成类型检查；另一种可用不能代替本次授权。
            if name == crate::media_generation::platform::TOOL_NAME {
                match arguments["type"].as_str() {
                    Some("image") => context.generate_scope.speech = false,
                    Some("speech") => context.generate_scope.image = false,
                    _ => {}
                }
                if !context.generate_scope.image && !context.generate_scope.speech {
                    return Err(ToolError::new(
                        "tool_unavailable",
                        "Generation type disabled",
                    ));
                }
            }
            // 不让已收回的扩展或只在其他作用域存在的同名工具进入根准入。
            if files.is_none() && catalog::is_catalog_call(name) {
                self.check_cli_visibility(name).await?;
            }
        }
        context.request_cancellation = Some(cancellation);
        crate::rpm::scope_root_request(context.tool_root(), async {
            match &self.context.subject {
                ToolSubject::Cli { user_id } => {
                    Box::pin(self.call_cli(user_id, name, arguments, &mut context, files)).await
                }
                ToolSubject::ApiKey(_) => {
                    let (arguments, artifacts) = if let Some((files, source)) = files {
                        let attached = self
                            .attach_cli_files(name, arguments, files, source)
                            .await?;
                        self.check_principal().await?;
                        attached
                    } else {
                        (arguments, Vec::new())
                    };
                    self.gateway
                        .tool_catalog_provider
                        .call_visible_tool(&self.gateway, name, arguments, &context, &self.scope)
                        .await
                        .map(|output| (output, artifacts))
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests;
