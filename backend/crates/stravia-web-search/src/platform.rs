use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};

use stravia_runtime_contract::Principal;
use stravia_runtime_contract::hook::{
    ActionBatch, EventKind, Hook, HookAction, HookDescriptor, HookEvent, HookId, HookRejection,
    HookSession, PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT, ReadExposureScope, ResponsePatch,
    SessionContext, ToolProgress, ToolProgressSink,
};
use stravia_runtime_contract::protocol::ids::Protocol;
use stravia_runtime_contract::protocol::ir::{
    AiItem, ContentBlock, MessageContent, NativeTool, NativeToolKind, Role,
    STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX, ToolChoice, WebSearchTool,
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

pub fn hook(gateway: Arc<dyn crate::host::PublicSearchHost>) -> Arc<dyn Hook> {
    Arc::new(WebSearchHook { gateway })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicSearchRequest {
    pub query: String,
    pub previous_turn_id: Option<SearchTurnId>,
    pub allowed_domains: Option<Vec<String>>,
}

pub async fn is_available(
    gateway: &dyn crate::host::PublicSearchHost,
    principal: &Principal,
) -> bool {
    authorized_search_access(gateway, principal).await.is_some()
}

async fn authorized_search_access(
    gateway: &dyn crate::host::PublicSearchHost,
    principal: &Principal,
) -> Option<crate::host::SearchAccess> {
    let access = gateway.authorize(principal).await?;
    if !gateway.runner_ready().await || !gateway.config().await.ok()?.enabled {
        return None;
    }
    Some(access)
}

pub async fn execute_request(
    gateway: &dyn crate::host::PublicSearchHost,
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
    gateway: Arc<dyn crate::host::PublicSearchHost>,
}

impl Hook for WebSearchHook {
    fn descriptor(&self) -> HookDescriptor {
        HookDescriptor {
            id: HookId::new("web-search"),
            event_kinds: vec![
                EventKind::Request,
                EventKind::UpstreamResponse,
                EventKind::ToolResult,
                EventKind::ClientOutput,
            ],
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
            anthropic_native_search: false,
            native_filters: None,
            current_leg_is_platform_only: false,
            pending_search_calls: HashMap::new(),
            completed_searches: Vec::new(),
        })
    }
}

struct CompletedAnthropicWebSearch {
    query: String,
    outcome: Result<Vec<SearchSource>, &'static str>,
}

struct WebSearchHookSession {
    gateway: Arc<dyn crate::host::PublicSearchHost>,
    principal: Principal,
    resolved: bool,
    anthropic_native_search: bool,
    native_filters: Option<DomainFilters>,
    current_leg_is_platform_only: bool,
    pending_search_calls: HashMap<String, String>,
    completed_searches: Vec<CompletedAnthropicWebSearch>,
}

#[async_trait]
impl HookSession for WebSearchHookSession {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String> {
        match event {
            HookEvent::Request {
                session, current, ..
            } if !self.resolved => {
                self.resolved = true;
                let native = native_web_search_tool(current);
                let filters = match native.map(DomainFilters::from_native_tool).transpose() {
                    Ok(filters) => filters,
                    Err(message) => return Ok(reject(400, "invalid_input", &message)),
                };
                if let Some(batch) = client_web_search_precedence(current) {
                    return Ok(batch);
                }
                if native.is_none() {
                    return Ok(ActionBatch::default());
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
                self.native_filters = filters;
                self.anthropic_native_search =
                    session.ingress.protocol == Protocol::AnthropicMessages;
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
                actions.push(HookAction::expose_read(ReadExposureScope::new(true, false)));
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
                self.current_leg_is_platform_only =
                    !classified.platform.is_empty() && classified.client.is_empty();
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
                    if self.anthropic_native_search
                        && let Some(query) =
                            extract_search_query(&arguments, |turn_id| async move {
                                match gateway.runner().await {
                                    Ok(runner) => runner.is_search_turn(principal, &turn_id).await,
                                    Err(_) => false,
                                }
                            })
                            .await
                    {
                        self.pending_search_calls
                            .insert(platform_call.call.id.as_str().to_owned(), query);
                    }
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
            HookEvent::ToolResult { result, .. } => {
                if !self.anthropic_native_search
                    || result.tool_id.as_str() != PUBLIC_WEB_SEARCH_TOOL_ID
                {
                    return Ok(ActionBatch::default());
                }
                let Some(query) = self.pending_search_calls.remove(result.call_id.as_str()) else {
                    return Ok(ActionBatch::default());
                };
                let outcome = if result.is_error {
                    let error_code = result
                        .content
                        .pointer("/error/code")
                        .and_then(Value::as_str);
                    Err(anthropic_web_search_error_code(error_code))
                } else {
                    let raw = result
                        .metadata
                        .get("stravia_web_search")
                        .unwrap_or(&result.content);
                    Ok(extract_web_search_sources(raw))
                };
                self.completed_searches
                    .push(CompletedAnthropicWebSearch { query, outcome });
                Ok(ActionBatch::default())
            }
            HookEvent::ClientOutput { response, .. } => {
                if !self.anthropic_native_search
                    || self.current_leg_is_platform_only
                    || self.completed_searches.is_empty()
                {
                    return Ok(ActionBatch::default());
                }
                let searches = std::mem::take(&mut self.completed_searches);
                let mut items = Vec::with_capacity(searches.len() * 2 + response.items.len());
                for search in searches {
                    let tool_use_id = format!(
                        "{STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX}{}",
                        stravia_runtime_contract::identifier::new_id()
                    );
                    items.push(AiItem {
                        role: Role::Assistant,
                        content: MessageContent::Blocks(vec![ContentBlock::ServerToolUse {
                            id: tool_use_id.clone().into(),
                            name: "web_search".into(),
                            input: json!({ "query": search.query }),
                            server_type: Some("server_tool_use".into()),
                            cache_control: None,
                        }]),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    });
                    let result_content = match search.outcome {
                        Ok(sources) => Value::Array(
                            sources
                                .into_iter()
                                .map(|source| {
                                    let title = source.title.unwrap_or_else(|| source.url.clone());
                                    json!({
                                        "type": "web_search_result",
                                        "url": source.url,
                                        "title": title,
                                        "encrypted_content": "",
                                        "page_age": Value::Null,
                                    })
                                })
                                .collect(),
                        ),
                        Err(error_code) => json!({
                            "type": "web_search_tool_result_error",
                            "error_code": error_code,
                        }),
                    };
                    items.push(AiItem {
                        role: Role::Assistant,
                        content: MessageContent::Blocks(vec![ContentBlock::ServerToolResult {
                            tool_use_id: tool_use_id.into(),
                            content: result_content,
                            content_kind: None,
                            server_type: Some("web_search_tool_result".into()),
                            cache_control: None,
                        }]),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    });
                }
                items.extend(response.items.iter().cloned());
                Ok(ActionBatch::one(HookAction::PatchResponse(
                    ResponsePatch::ReplaceItems(items),
                )))
            }
            _ => Ok(ActionBatch::default()),
        }
    }

    fn requires_terminal_buffering(&self) -> bool {
        self.anthropic_native_search
            || self
                .native_filters
                .as_ref()
                .is_some_and(|filters| filters.allowed_domains.is_some())
    }
}

async fn extract_search_query<F, Fut>(
    arguments: &serde_json::Map<String, Value>,
    is_search_turn: F,
) -> Option<String>
where
    F: FnOnce(SearchTurnId) -> Fut,
    Fut: Future<Output = bool>,
{
    let decoded = decode_read_input(Value::Object(arguments.clone())).ok()?;
    match parse_read_input(&decoded).ok()? {
        ReadTarget::Search(search) => Some(search.query),
        ReadTarget::Continuation(continuation) => {
            let turn_id = SearchTurnId::from_reference(&continuation.turn_path).ok()?;
            is_search_turn(turn_id)
                .await
                .then_some(continuation.question)
        }
        ReadTarget::Resource(_)
        | ReadTarget::SearchSource(_)
        | ReadTarget::ToolExecution(_)
        | ReadTarget::History(_) => None,
    }
}

fn extract_web_search_sources(raw: &Value) -> Vec<SearchSource> {
    if let Ok(parsed) = serde_json::from_value::<WebSearchResult>(raw.clone()) {
        return parsed.report.sources;
    }
    raw.pointer("/report/sources")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<SearchSource>>(value).ok())
        .unwrap_or_default()
}

fn anthropic_web_search_error_code(code: Option<&str>) -> &'static str {
    match code {
        Some("invalid_input" | "invalid_arguments") => "invalid_tool_input",
        Some("too_many_requests" | "rate_limited") => "too_many_requests",
        _ => "unavailable",
    }
}

pub fn native_web_search_requested(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> bool {
    native_web_search_tool(request).is_some()
}

fn native_web_search_tool(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> Option<&WebSearchTool> {
    request
        .parameters
        .native_tools
        .iter()
        .find_map(|tool| match tool {
            NativeTool::WebSearch(tool) => Some(tool),
            _ => None,
        })
}

fn client_web_search_precedence(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> Option<ActionBatch> {
    let client_owns_web_search = request
        .tools
        .iter()
        .flatten()
        .any(|tool| tool.name == PUBLIC_WEB_SEARCH_TOOL_NAME);
    if !client_owns_web_search {
        return None;
    }

    if !native_web_search_requested(request) {
        return Some(ActionBatch::default());
    }

    let mut parameters = request.parameters.clone();
    parameters
        .native_tools
        .retain(|tool| !matches!(tool, NativeTool::WebSearch(_)));
    let mut actions = vec![HookAction::PatchRequest(Box::new(
        stravia_runtime_contract::hook::RequestPatch::SetParameters(Box::new(parameters)),
    ))];
    if matches!(
        &request.tool_choice,
        Some(ToolChoice::Native(NativeToolKind::WebSearch))
    ) {
        actions.push(HookAction::PatchRequest(Box::new(
            stravia_runtime_contract::hook::RequestPatch::SetToolChoice(Some(ToolChoice::Named {
                name: PUBLIC_WEB_SEARCH_TOOL_NAME.into(),
            })),
        )));
    }
    Some(ActionBatch { actions })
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
    let decoded = decode_read_input(Value::Object(arguments.clone())).ok()?;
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
    fn from_native_tool(tool: &WebSearchTool) -> Result<Self, String> {
        if !tool.blocked_domains.is_empty() {
            return Err("blocked_domains is not supported".into());
        }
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
            "path": { "type": "string", "pattern": "^stravia://turns/[a-z]{28}$" },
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
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, ToolSpec};

    #[test]
    fn native_blocked_domain_filters_are_rejected_as_unsupported() {
        let tool = WebSearchTool {
            blocked_domains: vec!["spam.org".into()],
            ..Default::default()
        };
        assert!(DomainFilters::from_native_tool(&tool).is_err());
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

    fn client_web_search_request() -> AiRequest {
        let mut request = AiRequest::new("model", Vec::<AiItem>::new());
        request.tools = Some(vec![ToolSpec {
            name: PUBLIC_WEB_SEARCH_TOOL_NAME.into(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            strict: None,
            defer_loading: None,
        }]);
        request
    }

    #[test]
    fn client_function_wins_over_native_web_search_declaration() {
        let mut request = client_web_search_request();
        request
            .parameters
            .native_tools
            .push(NativeTool::WebSearch(WebSearchTool::default()));
        request
            .parameters
            .native_tools
            .push(NativeTool::CodeExecution(
                stravia_runtime_contract::protocol::ir::CodeExecutionTool::default(),
            ));
        request.tool_choice = Some(ToolChoice::Native(NativeToolKind::WebSearch));

        let batch = client_web_search_precedence(&request).expect("client-owned collision");

        assert_eq!(batch.actions.len(), 2);
        assert!(
            batch
                .actions
                .iter()
                .all(|action| !matches!(action, HookAction::Reject(_)))
        );
        assert!(batch.actions.iter().any(|action| matches!(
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
        assert!(batch.actions.iter().any(|action| matches!(
            action,
            HookAction::PatchRequest(patch)
                if matches!(
                    patch.as_ref(),
                    stravia_runtime_contract::hook::RequestPatch::SetToolChoice(
                        Some(ToolChoice::Named { name })
                    ) if name == PUBLIC_WEB_SEARCH_TOOL_NAME
                )
        )));
    }

    #[test]
    fn client_function_suppresses_transparent_web_search_injection() {
        let request = client_web_search_request();

        let batch = client_web_search_precedence(&request).expect("client-owned collision");

        assert!(batch.actions.is_empty());
    }

    struct ReadySearchHost;

    #[async_trait]
    impl crate::host::PublicSearchHost for ReadySearchHost {
        async fn authorize(&self, _principal: &Principal) -> Option<crate::host::SearchAccess> {
            Some(crate::host::SearchAccess {
                transparent_injection_enabled: false,
            })
        }

        async fn runner_ready(&self) -> bool {
            true
        }

        async fn config(&self) -> Result<crate::WebSearchConfig, crate::WebSearchError> {
            Ok(crate::WebSearchConfig {
                enabled: true,
                ..Default::default()
            })
        }

        async fn runner(&self) -> Result<WebSearchRunner, crate::WebSearchError> {
            Err(unavailable_error())
        }
    }

    fn hook_session_context(
        ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
    ) -> SessionContext {
        SessionContext {
            tools_fixed: false,
            request_id: "req-1".into(),
            run_id: "run-1".into(),
            interaction_id: None,
            ingress,
            transport: stravia_runtime_contract::hook::TransportKind::Http,
            principal: Principal::new("test-key"),
            transparent_injections: None,
            cancellation: stravia_runtime_contract::CancellationToken::new(),
            inherited_media_turns: Vec::new(),
            response_id: None,
            previous_response_id: None,
        }
    }

    #[tokio::test]
    async fn web_search_hook_strips_native_web_search_and_projects_anthropic_server_blocks() {
        use stravia_runtime_contract::hook::{
            ClassifiedToolCalls, ContextCompleteness, ContextSnapshot, PlatformToolCall,
            PlatformToolResult, RouteContext, ToolId,
        };
        use stravia_runtime_contract::protocol::ids::{
            ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24,
        };
        use stravia_runtime_contract::protocol::ir::{
            AiResponse, CodeExecutionTool, ToolCall, ToolResultContentKind,
        };

        let hook = hook(Arc::new(ReadySearchHost));
        let route = RouteContext {
            model_id: "claude".into(),
            provider_id: "p".into(),
            target_id: "t".into(),
            egress: Some(ANTHROPIC_MESSAGES_2023_06_01),
        };
        let empty_context = ContextSnapshot {
            system: None,
            items: Vec::new(),
            completeness: ContextCompleteness::Full,
            checkpoints: Vec::new(),
        };

        // 1. Anthropic ingress: strips NativeTool::WebSearch (keeping CodeExecution),
        //    exposes StraviaRead, tracks search call & result, and synthesizes Anthropic
        //    server_tool_use + web_search_tool_result blocks on final ClientOutput.
        let ctx = hook_session_context(ANTHROPIC_MESSAGES_2023_06_01);
        let mut session = hook.create_session(&ctx);
        assert!(
            !session.requires_terminal_buffering(),
            "requests without Anthropic native web_search must stream live without buffering"
        );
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
            session.requires_terminal_buffering(),
            "Anthropic native web_search requires terminal buffering to project server blocks"
        );

        // Round 0: platform-only StraviaRead search call.
        let platform_call = PlatformToolCall {
            tool_id: ToolId::new(PUBLIC_WEB_SEARCH_TOOL_ID),
            call: ToolCall {
                id: "call_search_1".into(),
                name: PUBLIC_WEB_SEARCH_TOOL_NAME.into(),
                arguments: json!({
                    "path": "stravia://search",
                    "body": {"question": "latest rust release"}
                })
                .to_string(),
            },
        };
        let hidden_classified = ClassifiedToolCalls {
            platform: vec![platform_call],
            client: Vec::new(),
        };
        let empty_resp = AiResponse::new("resp-0", "claude");
        session
            .handle(HookEvent::UpstreamResponse {
                session: &ctx,
                request: &request,
                response: &empty_resp,
                classified: &hidden_classified,
                route: &route,
                round: 0,
            })
            .await
            .expect("upstream response round 0");
        let hidden_client_out = session
            .handle(HookEvent::ClientOutput {
                session: &ctx,
                response: &empty_resp,
                route: &route,
                round: 0,
            })
            .await
            .expect("client output round 0");
        assert!(hidden_client_out.actions.is_empty());

        // ToolResult delivers search sources via stravia_web_search metadata.
        let search_payload = json!({
            "path": format!("stravia://turns/{}", "a".repeat(28)),
            "completion": "complete",
            "report": {
                "answer": "Rust 1.90 released.",
                "sources": [{
                    "path": format!("stravia://turns/{}/sources/1", "a".repeat(28)),
                    "url": "https://blog.rust-lang.org/1.90",
                    "title": "Announcing Rust 1.90"
                }],
                "limitations": []
            }
        });
        let mut metadata = serde_json::Map::new();
        metadata.insert("stravia_web_search".into(), search_payload.clone());
        let tool_result = PlatformToolResult {
            tool_id: ToolId::new(PUBLIC_WEB_SEARCH_TOOL_ID),
            call_id: "call_search_1".into(),
            content: search_payload,
            content_kind: ToolResultContentKind::Json,
            is_error: false,
            metadata,
        };
        session
            .handle(HookEvent::ToolResult {
                session: &ctx,
                result: &tool_result,
                route: &route,
                round: 0,
            })
            .await
            .expect("tool result");

        // Round 1: visible text response.
        let mut final_response = AiResponse::new("resp-1", "claude");
        final_response.items = vec![AiItem::output_text("Rust 1.90 is the latest release.")];
        session
            .handle(HookEvent::UpstreamResponse {
                session: &ctx,
                request: &request,
                response: &final_response,
                classified: &ClassifiedToolCalls::default(),
                route: &route,
                round: 1,
            })
            .await
            .expect("upstream response round 1");
        let visible_batch = session
            .handle(HookEvent::ClientOutput {
                session: &ctx,
                response: &final_response,
                route: &route,
                round: 1,
            })
            .await
            .expect("client output round 1");
        let [HookAction::PatchResponse(ResponsePatch::ReplaceItems(items))] =
            visible_batch.actions.as_slice()
        else {
            panic!(
                "expected ReplaceItems action, got {:?}",
                visible_batch.actions
            );
        };
        assert_eq!(items.len(), 3);
        let tool_use_id = match &items[0].content {
            MessageContent::Blocks(blocks) => match &blocks[0] {
                ContentBlock::ServerToolUse {
                    id,
                    name,
                    input,
                    server_type,
                    ..
                } => {
                    assert!(
                        id.as_str()
                            .starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX)
                    );
                    assert_eq!(name, "web_search");
                    assert_eq!(input, &json!({"query": "latest rust release"}));
                    assert_eq!(server_type.as_deref(), Some("server_tool_use"));
                    id.clone()
                }
                other => panic!("expected ServerToolUse, got {other:?}"),
            },
            other => panic!("expected blocks, got {other:?}"),
        };
        match &items[1].content {
            MessageContent::Blocks(blocks) => match &blocks[0] {
                ContentBlock::ServerToolResult {
                    tool_use_id: result_id,
                    content,
                    server_type,
                    ..
                } => {
                    assert_eq!(result_id, &tool_use_id);
                    assert_eq!(server_type.as_deref(), Some("web_search_tool_result"));
                    assert_eq!(content[0]["type"], "web_search_result");
                    assert_eq!(content[0]["url"], "https://blog.rust-lang.org/1.90");
                    assert_eq!(content[0]["title"], "Announcing Rust 1.90");
                    assert_eq!(content[0]["encrypted_content"], "");
                }
                other => panic!("expected ServerToolResult, got {other:?}"),
            },
            other => panic!("expected blocks, got {other:?}"),
        }
        assert!(matches!(
            &items[2].content,
            MessageContent::Text(text) if text.as_str() == "Rust 1.90 is the latest release."
        ));

        // 2. Non-Anthropic ingress (e.g. Open Responses / Codex): strips NativeTool::WebSearch
        //    too, and does NOT synthesize Anthropic server blocks.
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
        assert!(
            !responses_session.requires_terminal_buffering(),
            "non-Anthropic web_search sessions must not enable terminal buffering"
        );
    }
}
