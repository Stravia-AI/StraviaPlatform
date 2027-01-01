use crate::protocol::ir::{ContentBlock, ToolResultContentKind, ToolSpec};
use crate::{CancellationToken, Principal};
use async_trait::async_trait;
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PLATFORM_TOOL_EXECUTION_LIMIT: Duration = Duration::from_secs(120);
/// 公开有界平台工具（StraviaRead、generate、Web Search）的统一最大执行时长（15 分钟）。
pub const PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT: Duration = Duration::from_secs(15 * 60);
/// 公开平台工具的默认同步等待窗口（60 秒）；耗尽后转后台执行并返回执行引用。
pub const DEFAULT_PLATFORM_TOOL_SYNC_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformExecutionPolicy {
    Synchronous,
    Bounded,
    Query,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolId(String);

impl ToolId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ToolId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Immutable, platform-selected capabilities for one StraviaRead execution.
/// This is deliberately not deserializable from tool arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadExposureScope {
    basic: bool,
    query: bool,
    fetch: bool,
    image: bool,
    audio: bool,
    history: bool,
    skills: bool,
}

impl ReadExposureScope {
    pub const NONE: Self = Self {
        basic: false,
        ..Self::new(false, false)
    };
    /// 原生查询本身不授权基础读取或其余高级分支。
    pub const QUERY_ONLY: Self = Self {
        query: true,
        ..Self::NONE
    };
    /// 显式声明和公开工具 的候选范围；实际执行仍需验证 Key 与项目权限。
    pub const FULL: Self = Self::new(true, true).with_history().with_skills();

    pub const fn new(networking: bool, media: bool) -> Self {
        Self::branches(networking, networking, media, media)
    }

    /// 分别授权查询、网页读取、图片与 Office 理解、音频理解。不隐含历史回看。
    pub const fn branches(query: bool, fetch: bool, image: bool, audio: bool) -> Self {
        Self {
            basic: true,
            query,
            fetch,
            image,
            audio,
            history: false,
            skills: false,
        }
    }

    pub const fn with_skills(self) -> Self {
        Self {
            skills: true,
            ..self
        }
    }

    pub const fn skills(self) -> bool {
        self.skills
    }

    pub const fn with_history(self) -> Self {
        Self {
            history: true,
            ..self
        }
    }

    /// 所属文件读取与后台执行查询。
    pub const fn basic(self) -> bool {
        self.basic
    }

    /// 允许搜索及其研究续接。
    pub const fn query(self) -> bool {
        self.query
    }

    /// 允许直接读取网页。
    pub const fn fetch(self) -> bool {
        self.fetch
    }

    /// 允许图片与 Office 文档理解。
    pub const fn image(self) -> bool {
        self.image
    }

    /// 允许音频理解。
    pub const fn audio(self) -> bool {
        self.audio
    }

    pub const fn history(self) -> bool {
        self.history
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            basic: self.basic || other.basic,
            query: self.query || other.query,
            fetch: self.fetch || other.fetch,
            image: self.image || other.image,
            audio: self.audio || other.audio,
            history: self.history || other.history,
            skills: self.skills || other.skills,
        }
    }

    /// 仅保留两个范围都允许的分支。
    pub const fn intersection(self, other: Self) -> Self {
        Self {
            basic: self.basic && other.basic,
            query: self.query && other.query,
            fetch: self.fetch && other.fetch,
            image: self.image && other.image,
            audio: self.audio && other.audio,
            history: self.history && other.history,
            skills: self.skills && other.skills,
        }
    }
}

/// 平台选定的 StraviaGenerate 执行范围，不从模型参数反序列化。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenerateExposureScope {
    pub image: bool,
    pub speech: bool,
}

impl GenerateExposureScope {
    /// 显式声明和公开工具 仍须通过平台实时门禁。
    pub const FULL: Self = Self {
        image: true,
        speech: true,
    };

    /// 两个范围均可用的生成类型。
    pub const fn intersection(self, other: Self) -> Self {
        Self {
            image: self.image && other.image,
            speech: self.speech && other.speech,
        }
    }
}

/// 请求规划阶段预加载的透明注入偏好快照；不可由工具参数构造。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransparentInjectionSnapshot {
    /// 总开关同时决定是否提供基础读取。关闭时两个子范围均为空。
    pub enabled: bool,
    pub read: ReadExposureScope,
    pub generate: GenerateExposureScope,
}

impl TransparentInjectionSnapshot {
    /// Key 总开关开启时的候选范围，项目能力门禁由各工具校验。
    pub const fn enabled(history_recall: bool) -> Self {
        Self {
            enabled: true,
            read: if history_recall {
                ReadExposureScope::FULL
            } else {
                ReadExposureScope::new(true, true).with_skills()
            },
            generate: GenerateExposureScope::FULL,
        }
    }

    /// 用本次请求的允许范围裁剪已选项，不能开启新能力。
    pub const fn intersection(self, other: Self) -> Self {
        Self {
            enabled: self.enabled && other.enabled,
            read: self.read.intersection(other.read),
            generate: self.generate.intersection(other.generate),
        }
    }
}

#[derive(Clone)]
pub struct ToolExecutionContext {
    pub request_id: String,
    pub run_id: String,
    /// 调度方提供的工具调用 ID，与同次调用的结果关联；无调用 ID 时为 None。
    /// 不保证跨 Run 唯一，不从工具参数或后台执行引用推断。
    pub tool_call_id: Option<String>,
    /// In-memory Run admission attribution, resolved by the observation writer.
    pub interaction_id: Option<tokio::sync::watch::Receiver<Option<String>>>,
    pub principal: Principal,
    pub read_scope: ReadExposureScope,
    /// 由最终选中的模型轮次提供，后台交接后仍不可扩大。
    pub generate_scope: GenerateExposureScope,
    pub cancellation: CancellationToken,
    pub progress: Option<Arc<dyn ToolProgressSink>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProgress {
    pub call_id: String,
    pub phase: String,
    pub ordinal: u32,
    pub payload: Option<Value>,
}

pub trait ToolProgressSink: Send + Sync {
    fn emit(&self, progress: ToolProgress);
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlatformToolOutput {
    /// 请求以此文本结束本轮；仅限成功、单独调用且允许自由文本的模型轮次。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_delivery: Option<String>,
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    pub metadata: serde_json::Map<String, Value>,
}

impl PlatformToolOutput {
    pub fn ok(raw: Value) -> Self {
        Self {
            direct_delivery: None,
            content: vec![ContentBlock::Unknown { raw }],
            is_error: false,
            metadata: serde_json::Map::new(),
        }
    }

    pub fn error(raw: Value) -> Self {
        Self {
            direct_delivery: None,
            content: vec![ContentBlock::Unknown { raw }],
            is_error: true,
            metadata: serde_json::Map::new(),
        }
    }

    pub fn blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            direct_delivery: None,
            content,
            is_error: false,
            metadata: serde_json::Map::new(),
        }
    }

    pub fn with_metadata(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }
}

#[test]
fn direct_delivery_is_optional_on_the_wire() {
    let mut output = PlatformToolOutput::ok(Value::Null);
    let legacy = serde_json::to_value(&output).unwrap();
    assert!(legacy.get("direct_delivery").is_none());
    let decoded: PlatformToolOutput = serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.direct_delivery, None);
    output.direct_delivery = Some("ready".into());
    assert_eq!(
        serde_json::to_value(output).unwrap()["direct_delivery"],
        "ready"
    );
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlatformToolResult {
    pub tool_id: ToolId,
    pub call_id: String,
    pub content: Value,
    pub content_kind: ToolResultContentKind,
    pub is_error: bool,
    pub metadata: serde_json::Map<String, Value>,
}
impl PlatformToolResult {
    pub fn content_block(&self) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: self.call_id.clone().into(),
            content: self.content.clone(),
            content_kind: Some(self.content_kind),
            is_error: Some(self.is_error),
            cache_control: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PlatformToolError {
    pub message: String,
}

impl PlatformToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Metadata classifying a Platform Tool call for protocol-level activity cards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformToolActivityMetadata {
    pub kind: crate::protocol::ir::PlatformToolActivityKind,
    pub query: Option<String>,
    pub url: Option<String>,
}

#[async_trait]
pub trait PlatformTool: Send + Sync + 'static {
    fn id(&self) -> ToolId;
    fn external_name(&self) -> &str;

    /// 组合工具只允许由模型轮次直接启动；执行期间不占用子工具的并发门。
    /// 实现必须自行限定父执行期限，不能在后台重新发起一次组合。
    fn is_composite(&self) -> bool {
        false
    }
    /// 仅激活的组合入口可隐藏已获准的平台子工具，不授予额外调用权限。
    fn composed_only(&self, _child: &ToolId) -> bool {
        false
    }
    /// When `true`, provider tool exposure preserves `external_name()` (sanitized up to 64 chars)
    /// instead of prefixing it with `stravia__`.
    fn preserve_external_name(&self) -> bool {
        false
    }
    fn description(&self) -> Option<&str> {
        None
    }
    fn activity_label(&self) -> &str {
        "Running a platform tool"
    }
    /// Optional Tier-2 fallback title derived from stripped tool arguments when
    /// the model omits or supplies an unsafe `activity_title`. Must not expose
    /// internal `stravia://` URIs.
    fn activity_title_fallback(&self, _arguments: &Value) -> Option<String> {
        None
    }
    /// Optional activity classification metadata (`kind`, `query`, `url`) derived
    /// from stripped tool arguments.
    fn activity_metadata(&self, _arguments: &Value) -> PlatformToolActivityMetadata {
        PlatformToolActivityMetadata::default()
    }
    /// Optional structured result projection derived from stripped arguments and
    /// the completed tool result.
    fn activity_result(
        &self,
        _arguments: &Value,
        _result: &PlatformToolResult,
    ) -> Option<crate::protocol::ir::PlatformToolActivityResult> {
        None
    }
    fn execution_limit(&self) -> Option<Duration> {
        None
    }
    /// 公开调用的同步等待窗口；未声明时为 60 秒，与实际执行期限无关。
    fn synchronous_wait(&self) -> Option<Duration> {
        None
    }
    fn execution_policy(&self, _arguments: &Value) -> PlatformExecutionPolicy {
        PlatformExecutionPolicy::Synchronous
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Value;
    /// Whether the schema uses the provider's strict subset, including required
    /// properties. Runtime argument validation is still owned by the tool.
    fn strict_schema(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        arguments: Value,
        context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError>;
}

#[derive(Debug, Clone)]
pub struct ExposedPlatformTool {
    pub id: ToolId,
    pub provider_name: String,
    pub spec: ToolSpec,
}
