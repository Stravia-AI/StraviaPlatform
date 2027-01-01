use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;

use stravia_runtime_contract::Principal;
use stravia_runtime_contract::hook::{
    ActionBatch, EventKind, Hook, HookAction, HookDescriptor, HookEvent, HookId, HookRejection,
    HookSession, PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT, ReadExposureScope, ResponsePatch,
    SessionContext, ToolProgress, ToolProgressSink,
};
use stravia_runtime_contract::protocol::ir::{
    NativeTool, NativeToolKind, ToolChoice, WebSearchTool,
};

use stravia_web_access_contract::read_path::{
    ReadBody, ReadInput, ReadTarget, decode_read_input, parse_read_input,
};

use super::{
    SearchSource, SearchTurnId, WebSearchError, WebSearchEvent, WebSearchInput, WebSearchResult,
    WebSearchRunPolicy, WebSearchRunner,
};

pub const PUBLIC_WEB_SEARCH_TOOL_ID: &str = "stravia-read";
pub const PUBLIC_WEB_SEARCH_TOOL_NAME: &str = "StraviaRead";
const MAX_PUBLIC_DEADLINE: Duration = PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT;

pub fn hook(gateway: Arc<dyn crate::host::WebSearchHost>) -> Arc<dyn Hook> {
    Arc::new(WebSearchHook { gateway })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicSearchRequest {
    pub query: String,
    pub previous_turn_id: Option<SearchTurnId>,
    pub allowed_domains: Option<Vec<String>>,
}

pub async fn is_available(gateway: &dyn crate::host::WebSearchHost, principal: &Principal) -> bool {
    authorized_search_access(gateway, principal).await.is_some()
}

async fn authorized_search_access(
    gateway: &dyn crate::host::WebSearchHost,
    principal: &Principal,
) -> Option<crate::host::SearchAccess> {
    let access = gateway.authorize(principal).await?;
    if !gateway.runner_ready().await || !gateway.config_for_principal(principal).await.ok()?.enabled
    {
        return None;
    }
    Some(access)
}

pub async fn execute_request(
    gateway: &dyn crate::host::WebSearchHost,
    request: PublicSearchRequest,
    principal: Principal,
    cancellation: stravia_runtime_contract::CancellationToken,
    progress: Option<Arc<dyn ToolProgressSink>>,
) -> Result<WebSearchResult, WebSearchError> {
    if !is_available(gateway, &principal).await {
        return Err(unavailable_error());
    }
    let runner: WebSearchRunner = gateway.runner().await.map_err(|_| unavailable_error())?;
    let policy = request
        .allowed_domains
        .map(|allowed_domains| WebSearchRunPolicy { allowed_domains });
    let mut stream = runner.run(WebSearchInput {
        principal,
        query: request.query,
        previous_turn_id: request.previous_turn_id,
        policy,
        cancellation,
        deadline: Instant::now() + MAX_PUBLIC_DEADLINE,
    });
    while let Some(event) = stream.next().await {
        match event {
            WebSearchEvent::Completed(result) => {
                return Ok(result);
            }
            WebSearchEvent::Failed(error) => {
                return Err(error);
            }
            WebSearchEvent::Progress {
                call_id,
                phase,
                ordinal,
            } => {
                if let Some(progress) = progress.as_ref() {
                    progress.emit(ToolProgress {
                        call_id,
                        phase: search_phase_name(phase).into(),
                        ordinal,
                        payload: None,
                    });
                }
            }
            WebSearchEvent::RunStarted { .. } => {}
        }
    }
    Err(WebSearchError::new(
        "search_incomplete",
        "Web Search ended without a terminal result",
    ))
}

fn search_phase_name(phase: super::WebSearchPhase) -> &'static str {
    match phase {
        super::WebSearchPhase::Started => "started",
        super::WebSearchPhase::Searching => "searching",
        super::WebSearchPhase::Synthesizing => "synthesizing",
        super::WebSearchPhase::Completed => "completed",
        super::WebSearchPhase::Failed => "failed",
    }
}

fn unavailable_error() -> WebSearchError {
    WebSearchError::new("web_search_unavailable", "Web Search is unavailable")
}

struct WebSearchHook {
    gateway: Arc<dyn crate::host::WebSearchHost>,
}

impl Hook for WebSearchHook {
    fn descriptor(&self) -> HookDescriptor {
        HookDescriptor {
            id: HookId::new("web-search"),
            event_kinds: vec![EventKind::Request, EventKind::UpstreamResponse],
            requires_full_context: false,
            max_buffered_bytes: 0,
            max_delayed_events: 0,
        }
    }

    fn create_session(&self, context: &SessionContext) -> Box<dyn HookSession> {
        Box::new(WebSearchHookSession {
            gateway: self.gateway.clone(),
            principal: context.principal.clone(),
            resolved: context.tools_fixed,
            // 当前 SessionContext / RouteContext 没有目标原生缓存索引能力声明。
            supports_index: false,
            native_filters: None,
        })
    }
}

struct WebSearchHookSession {
    gateway: Arc<dyn crate::host::WebSearchHost>,
    principal: Principal,
    resolved: bool,
    supports_index: bool,
    native_filters: Option<DomainFilters>,
}

#[async_trait]
impl HookSession for WebSearchHookSession {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String> {
        match event {
            HookEvent::Request { current, .. } if !self.resolved => {
                self.resolved = true;
                let mut tools = native_web_search_tools(current);
                let Some(first) = tools.next() else {
                    return Ok(ActionBatch::default());
                };
                // 接管时会移除全部声明，不能让后置声明的限制被首项覆盖。
                let mut offline = false;
                let mut filters = DomainFilters::default();
                for tool in std::iter::once(first).chain(tools) {
                    if !tool.blocked_domains.is_empty() {
                        return Ok(reject(
                            400,
                            "invalid_input",
                            "blocked_domains is not supported",
                        ));
                    }
                    if let Err(message) = filters.restrict(tool) {
                        return Ok(reject(400, "invalid_input", &message));
                    }
                    offline |= tool.external_web_access == Some(false);
                }
                if offline {
                    return Ok(if self.supports_index {
                        ActionBatch::default()
                    } else {
                        reject(
                            422,
                            "unsupported_feature",
                            "The target does not support offline web search using a cached index (external_web_access=false)",
                        )
                    });
                }
                if authorized_search_access(self.gateway.as_ref(), &self.principal)
                    .await
                    .is_none()
                {
                    return Ok(reject(
                        403,
                        "web_search_unavailable",
                        "Web Search is unavailable",
                    ));
                }
                let mut parameters = current.parameters.clone();
                parameters
                    .native_tools
                    .retain(|tool| !matches!(tool, NativeTool::WebSearch(_)));
                let mut actions = Vec::with_capacity(3);
                actions.push(HookAction::PatchRequest(Box::new(
                    stravia_runtime_contract::hook::RequestPatch::SetParameters(Box::new(
                        parameters,
                    )),
                )));
                self.native_filters = Some(filters);
                if matches!(
                    &current.tool_choice,
                    Some(ToolChoice::Native(NativeToolKind::WebSearch))
                ) {
                    actions.push(HookAction::PatchRequest(Box::new(
                        stravia_runtime_contract::hook::RequestPatch::SetToolChoice(Some(
                            ToolChoice::Named {
                                name: PUBLIC_WEB_SEARCH_TOOL_NAME.into(),
                            },
                        )),
                    )));
                }
                actions.push(HookAction::expose_read(ReadExposureScope::QUERY_ONLY));
                Ok(ActionBatch { actions })
            }
            HookEvent::Request { current, .. } if self.native_filters.is_some() => {
                if matches!(
                    &current.tool_choice,
                    Some(ToolChoice::Named { .. }) | Some(ToolChoice::Required)
                ) {
                    return Ok(ActionBatch::one(HookAction::PatchRequest(Box::new(
                        stravia_runtime_contract::hook::RequestPatch::SetToolChoice(Some(
                            ToolChoice::Auto,
                        )),
                    ))));
                }
                Ok(ActionBatch::default())
            }
            HookEvent::UpstreamResponse { classified, .. } => {
                let Some(filters) = self.native_filters.as_ref() else {
                    return Ok(ActionBatch::default());
                };
                let mut actions = Vec::new();
                for platform_call in &classified.platform {
                    if platform_call.tool_id.as_str() != PUBLIC_WEB_SEARCH_TOOL_ID {
                        continue;
                    }
                    let Ok(arguments) = serde_json::from_str::<serde_json::Map<String, Value>>(
                        &platform_call.call.arguments,
                    ) else {
                        continue;
                    };
                    let gateway = self.gateway.as_ref();
                    let principal = &self.principal;
                    let Some(rewritten) =
                        rewritten_arguments(&arguments, filters, |turn_id| async move {
                            match gateway.runner().await {
                                Ok(runner) => runner.is_search_turn(principal, &turn_id).await,
                                Err(_) => false,
                            }
                        })
                        .await
                    else {
                        continue;
                    };
                    actions.push(HookAction::PatchResponse(ResponsePatch::SetToolArguments {
                        call_id: platform_call.call.id.clone().into_string(),
                        arguments: Value::Object(rewritten).to_string(),
                    }));
                }
                Ok(ActionBatch { actions })
            }
            _ => Ok(ActionBatch::default()),
        }
    }

    fn requires_terminal_buffering(&self) -> bool {
        self.native_filters
            .as_ref()
            .is_some_and(|filters| filters.allowed_domains.is_some())
    }
}

pub fn extract_web_search_sources(raw: &Value) -> Vec<SearchSource> {
    if let Ok(parsed) = serde_json::from_value::<WebSearchResult>(raw.clone()) {
        return parsed.report.sources;
    }
    raw.pointer("/report/sources")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<SearchSource>>(value).ok())
        .unwrap_or_default()
}

pub fn anthropic_web_search_error_code(code: Option<&str>) -> &'static str {
    match code {
        Some("invalid_input" | "invalid_arguments") => "invalid_tool_input",
        Some("too_many_requests" | "rate_limited") => "too_many_requests",
        _ => "unavailable",
    }
}

pub fn native_web_search_requested(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> bool {
    native_web_search_tools(request).next().is_some()
}

fn native_web_search_tools(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> impl Iterator<Item = &WebSearchTool> {
    request
        .parameters
        .native_tools
        .iter()
        .filter_map(|tool| match tool {
            NativeTool::WebSearch(tool) => Some(tool),
            _ => None,
        })
}

#[derive(Default)]
struct DomainFilters {
    allowed_domains: Option<Vec<String>>,
}

/// 用原生 web_search 声明的域名限制替换 StraviaRead 参数里的 `allowed_domains`。
///
/// 只改写搜索入口：`path` 为搜索 path，或为 `is_search_turn` 确认属于当前
/// Principal 的 Web Search 轮；媒体轮、资源 path 和无法解析的 path 保持原样。
/// 原生声明没有域名限制时同样不改写。只替换这一个字段，不注入其他字段。
async fn rewritten_arguments<F, Fut>(
    arguments: &serde_json::Map<String, Value>,
    filters: &DomainFilters,
    is_search_turn: F,
) -> Option<serde_json::Map<String, Value>>
where
    F: FnOnce(SearchTurnId) -> Fut,
    Fut: Future<Output = bool>,
{
    let allowed_domains = filters.allowed_domains.clone()?;
    // Invalid model arguments must reach the decoder unchanged, never be repaired here.
    let mut stripped = arguments.clone();
    stripped.remove(stravia_runtime_contract::protocol::ir::ACTIVITY_TITLE_PARAM);
    let decoded = decode_read_input(Value::Object(stripped)).ok()?;
    // Classify the path independently of its question without changing the call.
    let probe = ReadInput {
        path: decoded.path,
        body: Some(ReadBody {
            question: Some("probe".to_owned()),
            ..Default::default()
        }),
    };
    let applies = match parse_read_input(&probe).ok()? {
        ReadTarget::Search(_) => true,
        ReadTarget::Continuation(continuation) => {
            let turn_id = SearchTurnId::from_reference(&continuation.turn_path).ok()?;
            is_search_turn(turn_id).await
        }
        ReadTarget::Resource(_)
        | ReadTarget::SearchSource(_)
        | ReadTarget::ToolExecution(_)
        | ReadTarget::Skills(_)
        | ReadTarget::History(_) => false,
    };
    if !applies {
        return None;
    }
    let mut rewritten = arguments.clone();
    let body = rewritten.entry("body").or_insert(Value::Null);
    if body.is_null() {
        *body = serde_json::json!({});
    }
    body.as_object_mut()?
        .insert("allowed_domains".into(), serde_json::json!(allowed_domains));
    Some(rewritten)
}

impl DomainFilters {
    fn restrict(&mut self, tool: &WebSearchTool) -> Result<(), String> {
        let Some(domains) = Self::from_native_tool(tool)?.allowed_domains else {
            return Ok(());
        };
        if let Some(current) = &mut self.allowed_domains {
            current.retain(|domain| domains.contains(domain));
            if current.is_empty() {
                return Err("Conflicting allowed_domains across web search tools".into());
            }
        } else {
            self.allowed_domains = Some(domains);
        }
        Ok(())
    }
    fn from_native_tool(tool: &WebSearchTool) -> Result<Self, String> {
        if tool.allowed_domains.is_empty() {
            return Ok(Self::default());
        }
        if tool.allowed_domains.len() > 20 {
            return Err("allowed_domains cannot contain more than 20 entries".into());
        }
        let allowed_domains =
            stravia_web_access_contract::normalize_domains(tool.allowed_domains.clone())
                .map_err(|error| error.message)?;
        Ok(Self {
            allowed_domains: Some(allowed_domains),
        })
    }
}

fn reject(status: u16, code: &str, message: &str) -> ActionBatch {
    ActionBatch::one(HookAction::Reject(HookRejection {
        status,
        code: code.into(),
        message: message.into(),
    }))
}

fn search_report_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "description": "Search Report returned by the search backend.",
        "properties": {
            "answer": {
                "type": "string",
                "description": "Markdown answer."
            },
            "sources": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Turn-scoped source reference path."
                        },
                        "url": {
                            "type": "string",
                            "description": "Source URL."
                        },
                        "title": {
                            "type": "string",
                            "description": "Optional source title."
                        }
                    },
                    "required": ["path", "url"],
                    "additionalProperties": false
                }
            },
            "limitations": {
                "type": "array",
                "items": {
                    "type": "string"
                }
            }
        },
        "required": ["answer", "sources", "limitations"],
        "additionalProperties": false
    })
}

pub fn output_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "pattern": "^stravia://turns/(([A-Z][a-z]{2,6}){7}|[a-z]{28})$" },
            "completion": { "type": "string", "enum": ["complete"] },
            "report": search_report_schema(),
            "pagination": stravia_web_access_contract::read_path::pagination_schema()
        },
        "required": ["path", "completion", "report"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest};

    #[tokio::test]
    async fn native_blocked_domain_filters_are_rejected_as_unsupported() {
        let tool = WebSearchTool {
            blocked_domains: vec!["spam.org".into()],
            ..Default::default()
        };
        let actions = search_actions(vec![tool], false, false).await;
        assert!(
            matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 400 && r.code == "invalid_input")
        );
    }

    const SEARCH_PATH: &str = "stravia://search";
    const TURN_PATH: &str = "stravia://turns/abcdefghijklmnopqrstuvwxyzab";

    fn arguments(path: &str) -> serde_json::Map<String, Value> {
        serde_json::json!({
            "path": path,
            "body": {
                "question": "climate policy",
                "attachments": null,
                "allowed_domains": ["other.org"],
            },
        })
        .as_object()
        .expect("arguments")
        .clone()
    }

    fn example_filters() -> DomainFilters {
        DomainFilters::from_native_tool(&WebSearchTool {
            allowed_domains: vec!["Example.COM".into(), "example.com".into()],
            ..Default::default()
        })
        .expect("native allowed domains")
    }

    #[tokio::test]
    async fn native_empty_domain_filters_leave_model_arguments_unchanged() {
        let filters = DomainFilters::from_native_tool(&WebSearchTool::default())
            .expect("empty canonical filters");
        assert!(
            rewritten_arguments(&arguments(SEARCH_PATH), &filters, |_| async { true })
                .await
                .is_none()
        );
    }

    #[test]
    fn native_search_is_detected_across_ingress_protocols() {
        use stravia_runtime_contract::protocol::ir::{
            native_tool_from_anthropic, native_tool_from_chat_web_search_options,
            native_tool_from_gemini, native_tool_from_responses,
        };

        let tools = [
            native_tool_from_responses(&serde_json::json!({"type": "web_search"})),
            native_tool_from_responses(&serde_json::json!({"type": "web_search_preview"})),
            native_tool_from_anthropic(&serde_json::json!({
                "type": "web_search_20250305",
                "name": "web_search"
            })),
            native_tool_from_gemini(&serde_json::json!({"googleSearch": {}})),
            native_tool_from_gemini(&serde_json::json!({"googleSearchRetrieval": {}})),
            native_tool_from_chat_web_search_options(&serde_json::json!({})),
        ];
        for tool in tools {
            let mut request = AiRequest::new("model", Vec::<AiItem>::new());
            assert!(!native_web_search_requested(&request));
            request
                .parameters
                .native_tools
                .push(tool.expect("native search"));
            assert!(native_web_search_requested(&request));
        }
    }

    #[test]
    fn native_allowed_domain_filters_keep_validation_limits() {
        for domains in [
            vec!["https://example.com/path".into()],
            vec!["example.com".into(); 21],
        ] {
            let tool = WebSearchTool {
                allowed_domains: domains,
                ..Default::default()
            };
            assert!(DomainFilters::from_native_tool(&tool).is_err());
        }
    }

    #[tokio::test]
    async fn native_filters_do_not_repair_invalid_arguments() {
        for value in [
            serde_json::json!({"path": SEARCH_PATH, "question": "legacy"}),
            serde_json::json!({"path": SEARCH_PATH, "body": "not an object"}),
            serde_json::json!({"path": SEARCH_PATH, "body": {"question": "q", "unknown": "secret"}}),
        ] {
            assert!(
                rewritten_arguments(value.as_object().unwrap(), &example_filters(), |_| async {
                    true
                })
                .await
                .is_none()
            );
        }
    }

    #[tokio::test]
    async fn native_allowed_domains_replace_only_that_field_of_a_search() {
        let original = arguments(SEARCH_PATH);
        let rewritten = rewritten_arguments(&original, &example_filters(), |_| async {
            panic!("a new search needs no Turn lookup")
        })
        .await
        .expect("search override");

        assert_eq!(
            rewritten["body"]["allowed_domains"],
            serde_json::json!(["example.com"])
        );
        let mut expected = original.clone();
        expected
            .get_mut("body")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("allowed_domains".into(), serde_json::json!(["example.com"]));
        assert_eq!(rewritten, expected);
    }

    #[tokio::test]
    async fn native_allowed_domains_replace_those_of_a_search_continuation() {
        let rewritten = rewritten_arguments(
            &arguments(TURN_PATH),
            &example_filters(),
            |turn_id| async move { turn_id.reference() == TURN_PATH },
        )
        .await
        .expect("continuation override");

        assert_eq!(rewritten["path"], TURN_PATH);
        assert_eq!(
            rewritten["body"]["allowed_domains"],
            serde_json::json!(["example.com"])
        );
    }

    #[tokio::test]
    async fn native_allowed_domains_leave_media_turns_resources_and_invalid_paths_alone() {
        let filters = example_filters();
        // 媒体轮或不可见的 Turn：查询结果不是搜索轮。
        assert!(
            rewritten_arguments(&arguments(TURN_PATH), &filters, |_| async { false })
                .await
                .is_none()
        );
        for path in [
            "https://example.com/page".to_owned(),
            format!("{TURN_PATH}/sources/1"),
            format!("stravia://artifacts/{}", "a".repeat(55)),
            "stravia://tool-executions/abcdefghijklmnopqrstuvwxyzab".to_owned(),
            "search://plain".to_owned(),
            "not a path".to_owned(),
        ] {
            let mut input = arguments(&path);
            input
                .get_mut("body")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("question");
            assert!(
                rewritten_arguments(&input, &filters, |_| async { true })
                    .await
                    .is_none(),
                "{path}"
            );
        }
        let mut without_path = arguments(SEARCH_PATH);
        without_path.remove("path");
        assert!(
            rewritten_arguments(&without_path, &filters, |_| async { true })
                .await
                .is_none()
        );
    }

    struct ReadySearchHost(bool);

    #[async_trait]
    impl crate::host::WebSearchHost for ReadySearchHost {
        async fn authorize(&self, _principal: &Principal) -> Option<crate::host::SearchAccess> {
            self.0.then_some(crate::host::SearchAccess {
                transparent_injection_enabled: false,
            })
        }

        async fn runner_ready(&self) -> bool {
            true
        }

        async fn config_for_principal(
            &self,
            _: &Principal,
        ) -> Result<crate::WebSearchConfig, crate::WebSearchError> {
            Ok(crate::WebSearchConfig {
                enabled: true,
                ..Default::default()
            })
        }

        async fn execute_external_search(
            &self,
            _: &Principal,
            _: &str,
            _: stravia_vendor_sdk::SearchRequest,
            _: stravia_runtime_contract::CancellationToken,
            _: std::time::Instant,
        ) -> Result<crate::host::ExternalSearchExecution, crate::WebSearchError> {
            unreachable!("入口预检不执行搜索")
        }

        async fn runner(&self) -> Result<WebSearchRunner, crate::WebSearchError> {
            Err(unavailable_error())
        }
    }

    fn hook_session_context(
        ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
    ) -> SessionContext {
        SessionContext {
            custom_headers: Default::default(),
            tools_fixed: false,
            request_id: "req-1".into(),
            run_id: "run-1".into(),
            interaction_id: None,
            ingress,
            transport: stravia_runtime_contract::hook::TransportKind::Http,
            principal: Principal::new("test-key"),
            project_id: "project-1".into(),
            transparent_injections: None,
            cancellation: stravia_runtime_contract::CancellationToken::new(),
            inherited_media_turns: Vec::new(),
            response_id: None,
            previous_response_id: None,
        }
    }

    async fn search_actions(
        tools: Vec<WebSearchTool>,
        allowed: bool,
        supports_index: bool,
    ) -> Vec<HookAction> {
        use stravia_runtime_contract::hook::{ContextCompleteness, ContextSnapshot};
        let ctx = hook_session_context(
            stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
        );
        let mut session = WebSearchHookSession {
            gateway: Arc::new(ReadySearchHost(allowed)),
            principal: ctx.principal.clone(),
            resolved: false,
            native_filters: None,
            supports_index,
        };
        let snapshot = ContextSnapshot {
            system: None,
            items: vec![],
            completeness: ContextCompleteness::Full,
            checkpoints: vec![],
        };
        let mut request = AiRequest::new("model", vec![]);
        request.parameters.native_tools = tools.into_iter().map(NativeTool::WebSearch).collect();
        request.tool_choice = Some(ToolChoice::Native(NativeToolKind::WebSearch));
        session
            .handle(HookEvent::Request {
                session: &ctx,
                original: &snapshot,
                read_scope: ReadExposureScope::NONE,
                read_declared: false,
                current: &request,
                input_start: 0,
                context: &snapshot,
                route: None,
                round: 0,
            })
            .await
            .unwrap()
            .actions
    }

    #[tokio::test]
    async fn later_native_search_filters_cannot_be_ignored() {
        let restricted = |domain: &str| WebSearchTool {
            allowed_domains: vec![domain.into()],
            ..Default::default()
        };
        let mut filters = DomainFilters::default();
        filters.restrict(&WebSearchTool::default()).unwrap();
        filters
            .restrict(&WebSearchTool {
                allowed_domains: vec!["one.org".into(), "two.org".into()],
                ..Default::default()
            })
            .unwrap();
        filters.restrict(&restricted("Two.org")).unwrap();
        assert_eq!(filters.allowed_domains.unwrap(), ["two.org"]);
        for tools in [
            vec![WebSearchTool::default(), restricted("bad/path")],
            vec![restricted("example.com"), restricted("other.org")],
        ] {
            let actions = search_actions(tools, true, false).await;
            assert!(
                matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 400 && r.code == "invalid_input")
            );
        }
    }

    #[tokio::test]
    async fn native_search_mode_precedes_live_authorization() {
        let offline = WebSearchTool {
            external_web_access: Some(false),
            ..Default::default()
        };
        for allowed in [true, false] {
            let actions = search_actions(vec![offline.clone()], allowed, false).await;
            assert!(
                matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 422 && r.code == "unsupported_feature" && r.message.contains("external_web_access=false"))
            );
            assert!(
                search_actions(vec![offline.clone()], allowed, true)
                    .await
                    .is_empty()
            );
            let blocked = WebSearchTool {
                blocked_domains: vec!["spam.org".into()],
                ..offline.clone()
            };
            let actions =
                search_actions(vec![WebSearchTool::default(), blocked], allowed, true).await;
            assert!(
                matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 400 && r.code == "invalid_input" && r.message == "blocked_domains is not supported")
            );
        }
        let actions = search_actions(vec![WebSearchTool::default(), offline], true, false).await;
        assert!(matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 422));
        for access in [None, Some(true)] {
            let live = WebSearchTool {
                external_web_access: access,
                ..Default::default()
            };
            let actions = search_actions(vec![live.clone()], false, false).await;
            assert!(
                matches!(actions.as_slice(), [HookAction::Reject(r)] if r.status == 403 && r.code == "web_search_unavailable")
            );
            let actions = search_actions(vec![live], true, false).await;
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, HookAction::ExposeRead { .. }))
            );
        }
    }

    #[tokio::test]
    async fn web_search_hook_strips_native_web_search_without_anthropic_whole_turn_buffering() {
        use stravia_runtime_contract::hook::{ContextCompleteness, ContextSnapshot};
        use stravia_runtime_contract::protocol::ids::{
            ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24,
        };
        use stravia_runtime_contract::protocol::ir::CodeExecutionTool;

        let hook = hook(Arc::new(ReadySearchHost(true)));
        let empty_context = ContextSnapshot {
            system: None,
            items: Vec::new(),
            completeness: ContextCompleteness::Full,
            checkpoints: Vec::new(),
        };

        // 1. Anthropic ingress without domain filters: strips NativeTool::WebSearch
        //    (keeping CodeExecution), exposes StraviaRead, and streams live without
        //    whole-turn buffering (Anthropic server blocks are now projected live from
        //    unified PlatformToolActivity IR in the codec).
        let ctx = hook_session_context(ANTHROPIC_MESSAGES_2023_06_01);
        let mut session = hook.create_session(&ctx);
        assert!(!session.requires_terminal_buffering());
        let mut request = AiRequest::new("claude", Vec::<AiItem>::new());
        request
            .parameters
            .native_tools
            .push(NativeTool::WebSearch(WebSearchTool::default()));
        request
            .parameters
            .native_tools
            .push(NativeTool::CodeExecution(CodeExecutionTool::default()));
        request.tool_choice = Some(ToolChoice::Native(NativeToolKind::WebSearch));

        let req_batch = session
            .handle(HookEvent::Request {
                session: &ctx,
                original: &empty_context,
                read_scope: ReadExposureScope::NONE,
                read_declared: false,
                current: &request,
                input_start: 0,
                context: &empty_context,
                route: None,
                round: 0,
            })
            .await
            .expect("request hook");
        assert!(req_batch.actions.iter().any(|action| matches!(
            action,
            HookAction::PatchRequest(patch)
                if matches!(
                    patch.as_ref(),
                    stravia_runtime_contract::hook::RequestPatch::SetParameters(parameters)
                        if matches!(
                            parameters.native_tools.as_slice(),
                            [NativeTool::CodeExecution(_)]
                        )
                )
        )));
        assert!(req_batch.actions.iter().any(|action| matches!(
            action,
            HookAction::PatchRequest(patch)
                if matches!(
                    patch.as_ref(),
                    stravia_runtime_contract::hook::RequestPatch::SetToolChoice(
                        Some(ToolChoice::Named { name })
                    ) if name == PUBLIC_WEB_SEARCH_TOOL_NAME
                )
        )));
        assert!(
            req_batch
                .actions
                .iter()
                .any(|action| matches!(action, HookAction::ExposeRead { .. }))
        );
        assert!(
            !session.requires_terminal_buffering(),
            "Anthropic native web_search without domain filters must stream live without whole-turn buffering"
        );

        // 2. Non-Anthropic ingress (e.g. Open Responses / Codex): identical behavior.
        let responses_ctx = hook_session_context(OPEN_RESPONSES_2026_04_24);
        let mut responses_session = hook.create_session(&responses_ctx);
        let responses_req_batch = responses_session
            .handle(HookEvent::Request {
                session: &responses_ctx,
                original: &empty_context,
                read_scope: ReadExposureScope::NONE,
                read_declared: false,
                current: &request,
                input_start: 0,
                context: &empty_context,
                route: None,
                round: 0,
            })
            .await
            .expect("open responses request hook");
        assert!(responses_req_batch.actions.iter().any(|action| matches!(
            action,
            HookAction::PatchRequest(patch)
                if matches!(
                    patch.as_ref(),
                    stravia_runtime_contract::hook::RequestPatch::SetParameters(parameters)
                        if matches!(
                            parameters.native_tools.as_slice(),
                            [NativeTool::CodeExecution(_)]
                        )
                )
        )));
        assert!(!responses_session.requires_terminal_buffering());

        // 3. Domain filters still opt into terminal buffering so allowed_domains rewrite applies.
        let mut filtered_request = AiRequest::new("claude", Vec::<AiItem>::new());
        filtered_request
            .parameters
            .native_tools
            .push(NativeTool::WebSearch(WebSearchTool {
                allowed_domains: vec!["example.com".into()],
                ..Default::default()
            }));
        let mut filtered_session = hook.create_session(&ctx);
        filtered_session
            .handle(HookEvent::Request {
                session: &ctx,
                original: &empty_context,
                read_scope: ReadExposureScope::NONE,
                read_declared: false,
                current: &filtered_request,
                input_start: 0,
                context: &empty_context,
                route: None,
                round: 0,
            })
            .await
            .expect("filtered request hook");
        assert!(filtered_session.requires_terminal_buffering());
    }
}
