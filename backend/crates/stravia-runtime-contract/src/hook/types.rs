use super::*;
use crate::protocol::ids::ProtocolId;
use crate::protocol::ir::{
    AiItem, AiRequest, AiResponse, GenerationConfig, RequestParameters, ToolCall, ToolChoice,
    ToolSpec,
};
use async_trait::async_trait;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HookId(String);

impl HookId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HookId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    Request,
    UpstreamResponse,
    ToolResult,
    ClientOutput,
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportKind {
    Http,
    WebSocket,
}

/// Global display mode for Platform Tool activity projection (`platform_tool_display`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PlatformToolDisplay {
    #[default]
    Auto,
    Off,
}

impl PlatformToolDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

use crate::Principal;

#[derive(Debug, Clone)]
pub struct HookDescriptor {
    pub id: HookId,
    pub event_kinds: Vec<EventKind>,
    pub requires_full_context: bool,
    pub max_buffered_bytes: usize,
    pub max_delayed_events: usize,
}

impl HookDescriptor {
    pub fn all(id: impl Into<String>) -> Self {
        Self {
            id: HookId::new(id),
            event_kinds: vec![
                EventKind::Request,
                EventKind::UpstreamResponse,
                EventKind::ToolResult,
                EventKind::ClientOutput,
                EventKind::Stream,
            ],
            requires_full_context: false,
            max_buffered_bytes: 64 * 1024,
            max_delayed_events: 64,
        }
    }

    pub fn accepts(&self, event_kind: EventKind) -> bool {
        self.event_kinds.contains(&event_kind)
    }
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    /// 仅包含宿主显式选取的非敏感请求头。名称为小写，值仍是不可信输入。
    pub custom_headers: std::collections::BTreeMap<String, String>,
    /// Agent execution supplies an immutable tool allowlist; automatic exposure is disabled.
    pub tools_fixed: bool,
    pub request_id: String,
    pub run_id: String,
    /// In-memory attribution of the admitted Run, when observation is available.
    pub interaction_id: Option<tokio::sync::watch::Receiver<Option<String>>>,
    pub ingress: ProtocolId,
    pub transport: TransportKind,
    pub principal: Principal,
    pub project_id: String,
    /// 请求规划阶段预加载的透明注入偏好快照；未预加载时（如独立 Hook 测试）为 `None`。
    pub transparent_injections: Option<super::tool::TransparentInjectionSnapshot>,
    pub cancellation: crate::CancellationToken,
    pub inherited_media_turns: Vec<(usize, Vec<String>)>,
    pub response_id: Option<String>,
    pub previous_response_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RouteContext {
    pub model_id: String,
    pub provider_id: String,
    pub target_id: String,
    pub egress: Option<ProtocolId>,
}
pub enum HookEvent<'a> {
    Request {
        session: &'a SessionContext,
        original: &'a ContextSnapshot,
        read_scope: super::tool::ReadExposureScope,
        /// 客户端原始请求自行声明了 StraviaRead。其他 Hook 的平台暴露合并后也可能
        /// 等于 `ReadExposureScope::FULL`，因此不能从 `read_scope` 反推声明来源。
        read_declared: bool,
        current: &'a AiRequest,
        /// 已处理前缀只读；内容变换只处理 `current.items[input_start..]`。
        /// 上轮模型输出可能尚未经过 Request Hook，因此不等同于客户端 delta。
        input_start: usize,
        context: &'a ContextSnapshot,
        route: Option<&'a RouteContext>,
        round: u32,
    },
    UpstreamResponse {
        session: &'a SessionContext,
        request: &'a AiRequest,
        response: &'a AiResponse,
        classified: &'a ClassifiedToolCalls,
        route: &'a RouteContext,
        round: u32,
    },
    ToolResult {
        session: &'a SessionContext,
        result: &'a PlatformToolResult,
        route: &'a RouteContext,
        round: u32,
    },
    ClientOutput {
        session: &'a SessionContext,
        response: &'a AiResponse,
        route: &'a RouteContext,
        round: u32,
    },
}

impl HookEvent<'_> {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::Request { .. } => EventKind::Request,
            Self::UpstreamResponse { .. } => EventKind::UpstreamResponse,
            Self::ToolResult { .. } => EventKind::ToolResult,
            Self::ClientOutput { .. } => EventKind::ClientOutput,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RequestPatch {
    /// 范围相对于本轮未处理输入；宿主同时投影历史 gap，不从内容猜测来源。
    SpliceInput {
        range: std::ops::Range<usize>,
        items: Vec<AiItem>,
    },
    SetMediaRouting(Option<crate::protocol::ir::request::MediaRoutingPlan>),
    SetModel(String),
    SetSystem(Option<String>),
    SetGeneration(GenerationConfig),
    ReplaceTools(Option<Vec<ToolSpec>>),
    SetToolChoice(Option<ToolChoice>),
    SetParameters(Box<RequestParameters>),
    ReplaceContextSpans(Vec<ReplaceContextSpan>),
}

#[derive(Debug, Clone)]
pub enum ResponsePatch {
    ReplaceCanonical(Box<AiResponse>),
    SetContent(String),
    SetReasoning(Option<String>),
    ReplaceItems(Vec<AiItem>),
    SetToolArguments {
        call_id: String,
        arguments: String,
    },
    /// 记录本轮已验证的媒体理解 Turn ID（仅内部 Generation Chain 持久化，不改变客户端可见输出）。
    SetTrustedMediaTurnIds(Vec<String>),
}

impl ResponsePatch {
    pub fn modifies_client_output(&self) -> bool {
        !matches!(self, Self::SetTrustedMediaTurnIds(_))
    }
}

#[derive(Debug, Clone)]
pub enum ToolResultPatch {
    /// Replace the payload with business JSON, not serialized protocol content blocks.
    SetContent(serde_json::Value),
    SetError(bool),
    SetMetadata(serde_json::Map<String, serde_json::Value>),
}

#[derive(Debug, Clone)]
pub struct HookRejection {
    pub status: u16,
    pub code: String,
    pub message: String,
}
#[derive(Debug, Clone)]
pub enum HookAction {
    /// 同一 id 重复规划时替换；出口按 (priority, id) 升序追加。
    AppendSystemBlock {
        id: String,
        content: String,
        priority: i32,
    },
    PatchRequest(Box<RequestPatch>),
    PatchResponse(ResponsePatch),
    PatchToolResult(ToolResultPatch),
    ExposeTool(ToolId),
    /// Principal-authorized generation Route IDs, resolved once by the request hook.
    ExposeGenerate {
        image: Vec<String>,
        speech: Vec<String>,
    },
    ExposeRead {
        scope: super::tool::ReadExposureScope,
        /// 仅用于工具描述展示的能力范围；为 `None` 时与 `scope` 相同。
        /// 显式声明场景下执行范围保持 `FULL`，但描述只展示当前已启用的能力。
        advertised: Option<super::tool::ReadExposureScope>,
    },
    Respond(Box<AiResponse>),
    Reject(HookRejection),
    StreamAbort {
        message: String,
    },
}

impl HookAction {
    pub const fn expose_read(scope: super::tool::ReadExposureScope) -> Self {
        Self::ExposeRead {
            scope,
            advertised: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActionBatch {
    pub actions: Vec<HookAction>,
}

impl ActionBatch {
    pub fn one(action: HookAction) -> Self {
        Self {
            actions: vec![action],
        }
    }
}

#[derive(Debug, Clone)]
pub enum HookControl {
    Continue,
    Respond(Box<AiResponse>),
    Reject(HookRejection),
    StreamAbort { message: String },
}

pub struct ResponseHookOutcome {
    pub control: HookControl,
    pub modified: bool,
}
#[derive(Debug, Clone)]
pub struct PlatformToolCall {
    pub tool_id: ToolId,
    pub call: ToolCall,
}

#[derive(Debug, Clone, Default)]
pub struct ClassifiedToolCalls {
    pub platform: Vec<PlatformToolCall>,
    pub client: Vec<ToolCall>,
}

#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error("hook {hook_id} failed: {message}")]
    Failed { hook_id: HookId, message: String },
    #[error("hook {hook_id} cancelled")]
    Cancelled { hook_id: HookId },
    #[error("hook {hook_id} returned an action invalid for {event:?}: {message}")]
    InvalidAction {
        hook_id: HookId,
        event: EventKind,
        message: String,
    },
    #[error("hook runtime state is invalid: {message}")]
    Runtime { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSkip {
    pub hook_id: HookId,
    pub event: EventKind,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticVariant {
    Text,
    Refusal,
    Thinking,
    ReasoningSummary,
    ToolCall(usize),
}

#[async_trait]
pub trait HookSession: Send {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String>;

    fn stream_transformer(&mut self) -> Option<&mut dyn StreamTransformer> {
        None
    }

    fn requires_terminal_buffering(&self) -> bool {
        true
    }
}

pub trait Hook: Send + Sync + 'static {
    fn descriptor(&self) -> HookDescriptor;
    fn create_session(&self, context: &SessionContext) -> Box<dyn HookSession>;
}
