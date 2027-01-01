//! StraviaRead 的唯一 path 契约：统一读取表达式的解析与工具 schema。
//!
//! 模型提供 `path` 字符串和可选的 `body` 对象，由 [`parse_read_input`] 解析为
//! [`ReadTarget`]。这里没有任何 percent 解码或编码路径：自由文本放在 `body.question`，
//! 结构化选项写成 path 末尾的 `:` 选择器。
//!
//! 支持的 path 形式：
//! - `stravia://search`：搜索；搜索文本放在 `question`，`allowed_domains` 限定最终来源。
//! - `stravia://turns/<turn-id>`：续接上一轮（7 词紧凑词表 CamelCase ID，短期双读旧 28 位小写 ID）；问题放在 `question`，附加媒体放在 `attachments`，
//!   域名限制放在 `allowed_domains`。解析器不知道 turn 的类型，两者由 core 在查明类型后校验。
//! - `stravia://turns/<turn-id>/sources/<ordinal>[选择器]`：读取已有搜索轮中第 `ordinal`
//!   （1-based，无前导零）条来源指向的公网资源；接受与公网资源相同的选择器与 `question`，
//!   归属与存在性由 core 按当前 Principal 校验。
//! - `stravia://tool-executions/<id>`：观察已有执行；等待秒数放在 `wait`。
//! - `stravia://artifacts/<artifact-id>[选择器]`：Artifact 资源（7 词紧凑词表 CamelCase ID，短期双读旧 55 位小写摘要 ID）。
//! - `stravia://skills[/<slug>[/<relative-file>[:selector]]]`：技能索引、说明和附属文件。
//! - `http(s)://…[选择器]`：公网资源。
//! - `stravia://history/…[选择器]`：历史回看的目录、交互转录与工具文件（[`HistoryNode`]）；
//!   根目录、链路目录和转录接受 `question` 在该范围内检索，工具文件不接受；选择器只有行范围（仅文件）与 `cursor=`，
//!   `question` 与两者互斥。是否可用由 core 按执行范围判定。
//!
//! 资源路径与历史路径接受选择器，从 path 末尾按 `:` 自右向左剥离：
//! `raw`、`download`、`cursor=<base64url>`，以及行范围 `N`、`N-M`、`N+K`、`-K`
//! （逗号分隔多段）。剥离有“底线”：Artifact 的底线是 `stravia://artifacts/` 前缀结束处；HTTP(S) 的
//! 底线是 authority 结束处，即 `scheme://` 之后第一个 `/`、`?` 或 `#`。没有该字符时
//! 不剥离，因此 `https://host:8080` 里的 `:8080` 是端口。token 严格符合语法才剥离，
//! 否则停止，剩余部分按字面作为地址。源 URL 本身以选择器形态结尾时，把那个 `:`
//! 写成 `%3A`；`%3A` 原样发往源站。
//!
//! 旧语法（`search://`、`query://`、`#stravia?`、Artifact 的 `?options`、`?wait=`）
//! 不保留别名，只返回带正确写法的错误。
//!
//! [`input_schema`] 是 公开工具 使用的宽松形式（只有 `path` 必填）；[`model_input_schema`]
//! 是模型工具声明使用的形式（`path` 与可为 `null` 的 `body` 必填）。
//! `body` 是自由对象，具体字段按能力在工具说明中描述。

use serde::{Deserialize, Serialize};

use crate::normalize_domains;

/// 搜索文本的最大字节数，与 Web Search 执行侧既有限制一致。
pub const MAX_SEARCH_TEXT_BYTES: usize = 64 * 1024;
/// `allowed_domains` 在规范化前允许的原始条目上限。
pub const MAX_ALLOWED_DOMAINS: usize = 20;
/// 行范围允许的最大分段数。
pub const MAX_LINE_SELECTIONS: usize = 16;

const READ_SCHEME_PREFIX: &str = "stravia://";
/// 新搜索的资源根；搜索词通过 `body.question` 单独提交。
pub const SEARCH_PATH: &str = "stravia://search";
const TURN_REFERENCE_PREFIX: &str = "stravia://turns/";
const TOOL_EXECUTION_PREFIX: &str = "stravia://tool-executions/";
const ARTIFACT_REFERENCE_PREFIX: &str = "stravia://artifacts/";
/// 历史回看根目录；所有历史目录都以 `/` 结尾。
pub const HISTORY_ROOT: &str = "stravia://history/";
const HISTORY_SCHEME_PATH: &str = "stravia://history";
/// 历史 id 段的最大字节数；平台 id 为 28 位，上限留给升级前保留的旧格式 id。
const MAX_HISTORY_ID_LEN: usize = 64;
/// 旧 HTTP(S) 工具选项所在的保留 fragment 前缀。
const LEGACY_OPTIONS_FRAGMENT_PREFIX: &str = "stravia?";
#[cfg(test)]
const TURN_ID_LEN: usize = 28;
#[cfg(test)]
const ARTIFACT_DIGEST_LEN: usize = 55;

/// StraviaRead 工具的全部输入。
///
/// JSON 中的 `null` 与字段缺省含义相同；旧顶层 `url`、`previous_path` 等字段由
/// `deny_unknown_fields` 明确拒绝，不做兼容别名。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReadInput {
    pub path: String,
    #[serde(default)]
    pub body: Option<ReadBody>,
}

/// Optional path-specific read parameters.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReadBody {
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub attachments: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(default)]
    pub wait: Option<u64>,
}

/// 解析后的读取目标。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadTarget {
    Search(SearchTarget),
    Continuation(ContinuationTarget),
    SearchSource(SearchSourcePath),
    Resource(ResourcePath),
    ToolExecution(ToolExecutionPath),
    History(HistoryPath),
    Skills(SkillPath),
}

/// 无 slug 表示目录；只有 slug 时返回 SKILL.md 和附属文件清单。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillPath {
    pub slug: Option<String>,
    pub path: Option<String>,
    pub options: ReadOptions,
}

/// URI 和 CLI 下载共享保守的可移植路径语法，不解码转义。
pub fn valid_skill_slug(slug: &str) -> bool {
    (1..=64).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && valid_skill_path(slug)
}

pub fn valid_skill_path(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !stem.is_empty()
                && part.len() <= 255
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !matches!(
                    stem.as_bytes(),
                    [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
                )
        })
}

/// 一次历史回看读取；是否允许由 core 按执行范围判定，解析器只校验语法。
///
/// 根目录、链路目录和转录可用 `question` 在该范围内检索；工具文件不接受检索。
/// 目录只可能带 `cursor`；文件带行范围或 `cursor`，两者互斥。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryPath {
    pub node: HistoryNode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<LineSelection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
}

/// 历史路径节点：段数决定类型，目录以 `/` 结尾，文件不以 `/` 结尾。
///
/// id 只是定位用的不透明字符串，不证明存在或归属；core 按 Principal 校验。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum HistoryNode {
    /// `stravia://history/`：当前 Principal 的交互链路目录。
    Root,
    /// `stravia://history/<root-id>/`：一条链路内的 Interaction 目录。
    Chain { root_id: String },
    /// `stravia://history/<root-id>/<interaction-id>`：交互转录文件。
    Transcript {
        root_id: String,
        interaction_id: String,
    },
    /// `stravia://history/<root-id>/<interaction-id>/tools/<n>`：第 n 次工具调用，从 1 开始。
    Tool {
        root_id: String,
        interaction_id: String,
        index: u32,
    },
}

impl HistoryNode {
    /// 不带选择器的规范路径，与 [`parse_read_input`] 接受的写法一一对应。
    pub fn address(&self) -> String {
        match self {
            Self::Root => HISTORY_ROOT.to_owned(),
            Self::Chain { root_id } => format!("{HISTORY_ROOT}{root_id}/"),
            Self::Transcript {
                root_id,
                interaction_id,
            } => format!("{HISTORY_ROOT}{root_id}/{interaction_id}"),
            Self::Tool {
                root_id,
                interaction_id,
                index,
            } => format!("{HISTORY_ROOT}{root_id}/{interaction_id}/tools/{index}"),
        }
    }
}

/// 一次搜索读取。
///
/// `allowed_domains` 为 `None` 表示字段缺省：新根搜索即无限制，续接时由调用方按
/// 父策略解析继承；`Some` 为显式非空列表，整体替换父策略。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchTarget {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
}

/// 一次轮次续接；具体是搜索轮还是媒体轮由 core 用 `TurnChainStore::node_kind` 判定。
///
/// `turn_path` 是精确的 `stravia://turns/<id>`；`attachments` 已按逐项规则校验，可为空。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContinuationTarget {
    pub turn_path: String,
    pub question: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
}

/// 一次搜索来源读取：`stravia://turns/<turn-id>/sources/<ordinal>[选择器]`。
///
/// `turn_path` 是精确的 `stravia://turns/<turn-id>`，`ordinal` 为从 1 开始的来源序号。
/// 归属、存在性与来源 URL 均由 core 从 Turn Chain 查验，路径本身不授予权限。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchSourcePath {
    pub turn_path: String,
    pub ordinal: u32,
    #[serde(default)]
    pub options: ReadOptions,
}

/// 一次资源读取：HTTP(S) URL 或 Artifact Reference。
///
/// `url` 保留源 URL 的 path、query 与普通 fragment；只剥离末尾的 `:` 选择器。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourcePath {
    pub url: String,
    #[serde(default)]
    pub options: ReadOptions,
}

/// 资源读取选项；全部缺省表示默认读取。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default)]
    pub raw: bool,
    #[serde(default)]
    pub download: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<LineSelection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Read-only observation of an existing execution; `wait` never changes its deadline.
///
/// `wait_seconds` 缺省为 0；正数只等待当前查询，不创建执行或延长原期限。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolExecutionPath {
    pub id: String,
    pub wait_seconds: u64,
}

/// 一次行选择，行号 1-based，按源文本 LF 计行。
///
/// 解析产生的列表经过排序与合并的规范化：有界区间一律为
/// [`LineSelection::Inclusive`]，开放区间（到 EOF）为 [`LineSelection::From`]，
/// [`LineSelection::Last`] 依赖总行数，只能在末尾保留（多个 `Last` 合并为最大
/// 计数），与绝对区间的最终合并由快照层在已知总行数后完成。
/// [`LineSelection::Count`] 仅供直接构造方使用。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LineSelection {
    /// 从该行到 EOF。
    From(u64),
    /// 闭区间 `[start, end]`。
    Inclusive { start: u64, end: u64 },
    /// 从 `start` 起共 `count` 行。
    Count { start: u64, count: u64 },
    /// 最后 `count` 行。
    Last(u64),
}

/// path 与字段解析错误。
///
/// Display 消息不回显完整 URL、question 或其他字段值，并给出可执行的正确写法。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadPathError {
    /// Invalid external input; the message contains only trusted field names and guidance.
    #[error("{message}")]
    InvalidInput { message: &'static str },
    /// path 为空或仅空白。
    #[error("read path must not be blank")]
    BlankPath,
    /// 旧 `search://` 或 `query://` 表达式。
    #[error(
        "legacy search paths are not accepted; set path to `stravia://search` and put the search text in body.question"
    )]
    LegacySearchScheme,
    /// 不是受支持的 path 形式。
    #[error(
        "read path must be `stravia://search`, a `stravia://turns/<turn-id>`, a `stravia://turns/<turn-id>/sources/<n>`, a `stravia://tool-executions/<id>`, a `stravia://artifacts/<artifact-id>`, or an absolute http(s) URL"
    )]
    InvalidScheme,
    /// HTTP(S) URL 结构非法。
    #[error(
        "invalid http(s) URL; use an absolute URL and add a trailing slash after a bare host:port"
    )]
    InvalidUrl,
    /// 精确匹配的 path 带上了后缀或选择器。
    #[error("`{target}` accepts no suffix; {hint}")]
    UnexpectedSuffix {
        target: &'static str,
        hint: &'static str,
    },
    /// 该 path 形式缺少必填字段。
    #[error("`body.{field}` is required for {target}; {hint}")]
    MissingField {
        field: &'static str,
        target: &'static str,
        hint: &'static str,
    },
    /// 字段在该 path 形式下不允许出现。
    #[error("`body.{field}` is not accepted for {target}; remove it or set it to null; {hint}")]
    FieldNotAllowed {
        field: &'static str,
        target: &'static str,
        hint: &'static str,
    },
    /// `question` 超过 [`MAX_SEARCH_TEXT_BYTES`]。
    #[error("body.question must not exceed 65536 UTF-8 bytes; shorten it")]
    QuestionTooLarge,
    /// `allowed_domains` 原始条目超过 [`MAX_ALLOWED_DOMAINS`] 项。
    #[error(
        "body.allowed_domains accepts at most 20 entries before normalization; remove excess entries"
    )]
    TooManyAllowedDomains { count: usize },
    /// `allowed_domains` 含无效条目或规范化后无可保留条目。
    #[error(
        "body.allowed_domains entries must be valid domain filters; replace invalid entries with domains such as `docs.rs`, or remove the field"
    )]
    InvalidAllowedDomains,
    /// `attachments` 条目不是精确 Artifact Reference 或公网 http(s) URL。
    #[error(
        "body.attachments entries must be exact `stravia://artifacts/<artifact-id>` paths or public http(s) URLs, without `:` selectors or tool option fragments; replace invalid entries or remove the field"
    )]
    InvalidAttachment,
    /// `attachments` 含重复条目。
    #[error("body.attachments must not contain duplicate entries; remove duplicates")]
    DuplicateAttachment,
    /// Artifact 引用不是裸身份或身份字符非法。
    #[error("invalid Artifact Reference: {reason}")]
    InvalidArtifactReference { reason: &'static str },
    /// Turn 引用不是精确的稳定 URI。
    #[error(
        "invalid Turn Reference; use exactly `stravia://turns/<turn-id>` with a valid turn id"
    )]
    InvalidTurnReference,
    /// Search Source 引用不是精确的稳定 URI 或序号非法。
    #[error(
        "invalid Search Source Reference; use `stravia://turns/<turn-id>/sources/<n>` with a valid turn id and a 1-based source number"
    )]
    InvalidSearchSourceReference,
    /// Tool Execution 引用不是精确的稳定 URI。
    #[error(
        "invalid Tool Execution Reference; use exactly `stravia://tool-executions/<id>` with a valid tool execution id"
    )]
    InvalidToolExecutionReference,
    /// 同一种选择器出现多次。
    #[error("`{selector}` may appear at most once in path; remove the duplicate selector")]
    DuplicateSelector { selector: &'static str },
    /// 旧 `?options` 语法；已改为 `:` 选择器。
    #[error(
        "legacy path options are not accepted; options are `:` selectors such as :raw, :download or :1-50; put questions in the body.question field"
    )]
    LegacyOptionsSyntax,
    /// 旧 `?wait=` 语法；已改为 `wait` 字段。
    #[error("legacy `?wait=` is not accepted; put the wait seconds in the body.wait field")]
    LegacyWaitParameter,
    /// 行选择语法或数值非法。
    #[error("invalid lines selection: {reason}")]
    InvalidLineSelection { reason: &'static str },
    /// 选择器互斥或上下文限制被违反。
    #[error("conflicting read options: {reason}")]
    ConflictingOptions { reason: &'static str },
    /// 历史路径的结构或选择器非法；`reason` 给出正确写法。
    #[error("invalid history path: {reason}")]
    InvalidHistoryPath { reason: &'static str },
}

/// Public tool schema: only `path` is required; body contents are documented by the caller.
pub fn input_schema() -> serde_json::Value {
    read_schema(false)
}

/// Model schema: both properties are required, with a nullable free-form body.
pub fn model_input_schema() -> serde_json::Value {
    read_schema(true)
}

fn read_schema(model: bool) -> serde_json::Value {
    let required = if model {
        vec!["path", "body"]
    } else {
        vec!["path"]
    };
    serde_json::json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "minLength": 1,
                "description": "Resource path; append `:` selectors such as :raw, :download or :1-50." },
            "body": { "type": ["object", "null"], "additionalProperties": true }
        },
        "required": required,
        "additionalProperties": false
    })
}

/// 工具交付分页元数据；不改变研究或媒体完整报告的校验契约。
pub fn pagination_schema() -> serde_json::Value {
    serde_json::json!({
        "type":"object",
        "properties":{
            "read_path":{"type":"string"},
            "next_path":{"type":"string"},
            "representation":{"type":"string","enum":["text","markdown","raw"]},
            "returned_ranges":{"type":"array","items":{
                "type":"object",
                "properties":{
                    "start_line":{"type":"integer","minimum":1},
                    "end_line":{"type":"integer","minimum":1},
                    "start_byte":{"type":"integer","minimum":0},
                    "end_byte":{"type":"integer","minimum":0}
                },
                "required":["start_line","end_line","start_byte","end_byte"],
                "additionalProperties":false
            }},
            "has_more":{"type":"boolean"},
            "source_truncated":{"type":"boolean"},
            "limitations":{"type":"array","items":{"type":"string"}},
            "source_url":{"type":"string"},
            "question_applied":{"type":"boolean"}
        },
        "required":["read_path","representation","returned_ranges","has_more","source_truncated","limitations"],
        "additionalProperties":false
    })
}

/// Decode untrusted arguments without exposing field values or unknown field names in errors.
pub fn decode_read_input(arguments: serde_json::Value) -> Result<ReadInput, ReadPathError> {
    validate_read_input(&arguments)?;
    serde_json::from_value(arguments).map_err(|_| ReadPathError::InvalidInput {
        message: "invalid arguments; send a string path and an object or null body",
    })
}

/// Decode borrowed arguments without cloning the JSON value.
pub fn decode_read_input_ref(arguments: &serde_json::Value) -> Result<ReadInput, ReadPathError> {
    validate_read_input(arguments)?;
    ReadInput::deserialize(arguments).map_err(|_| ReadPathError::InvalidInput {
        message: "invalid arguments; send a string path and an object or null body",
    })
}

fn validate_read_input(arguments: &serde_json::Value) -> Result<(), ReadPathError> {
    let invalid = |message| ReadPathError::InvalidInput { message };
    let object = arguments.as_object().ok_or_else(|| {
        invalid("arguments must be an object with path and optional body; send a JSON object")
    })?;
    for key in object.keys() {
        let message = match key.as_str() {
            "path" | "body" => continue,
            "question" => "top-level question is not accepted; move it to body.question",
            "attachments" => "top-level attachments is not accepted; move it to body.attachments",
            "allowed_domains" => {
                "top-level allowed_domains is not accepted; move it to body.allowed_domains"
            }
            "wait" => "top-level wait is not accepted; move it to body.wait",
            _ => "unknown top-level field; remove it and use only path and body",
        };
        return Err(invalid(message));
    }
    if !object.get("path").is_some_and(serde_json::Value::is_string) {
        return Err(invalid(
            "path is required and must be a string; set path to a supported read path",
        ));
    }
    if let Some(body) = object.get("body").filter(|body| !body.is_null()) {
        let body = body.as_object().ok_or_else(|| {
            invalid("body must be an object or null, not a JSON string; send the object directly")
        })?;
        for (key, value) in body {
            let message = match key.as_str() {
                "question" if !value.is_null() && !value.is_string() => {
                    "body.question must be a string or null; supply text or remove it"
                }
                "attachments"
                    if !value.is_null()
                        && !value
                            .as_array()
                            .is_some_and(|v| v.iter().all(serde_json::Value::is_string)) =>
                {
                    "body.attachments must be an array of strings or null; supply string entries or remove it"
                }
                "allowed_domains"
                    if !value.is_null()
                        && !value
                            .as_array()
                            .is_some_and(|v| v.iter().all(serde_json::Value::is_string)) =>
                {
                    "body.allowed_domains must be an array of strings or null; supply string entries or remove it"
                }
                "wait" if !value.is_null() && value.as_u64().is_none() => {
                    "body.wait must be a non-negative integer or null; supply whole seconds or remove it"
                }
                "question" | "attachments" | "allowed_domains" | "wait" => continue,
                _ => {
                    "unknown body field; remove it and use only body.question, body.attachments, body.allowed_domains, or body.wait"
                }
            };
            return Err(invalid(message));
        }
    }
    Ok(())
}

/// 解析 [`ReadInput`] 为读取目标。
///
/// 每种 path 形式只接受表中列出的字段；其余字段报错，不做静默忽略。零值字段先按
/// [`PresentFields`] 归一为缺省，不参与这一校验。
pub fn parse_read_input(input: &ReadInput) -> Result<ReadTarget, ReadPathError> {
    let path = input.path.as_str();
    if path.trim().is_empty() {
        return Err(ReadPathError::BlankPath);
    }
    if path.starts_with("search://") || path.starts_with("query://") {
        return Err(ReadPathError::LegacySearchScheme);
    }
    let fields = PresentFields::of(input);
    if path == SEARCH_PATH {
        return parse_search(&fields);
    }
    if path.starts_with(SEARCH_PATH) {
        return Err(ReadPathError::UnexpectedSuffix {
            target: "stravia://search",
            hint: "put the search text in body.question",
        });
    }
    if path.starts_with(TURN_REFERENCE_PREFIX) {
        return parse_turn_path(&fields, path);
    }
    if path.starts_with(TOOL_EXECUTION_PREFIX) {
        return parse_tool_execution(&fields, path);
    }
    if path.starts_with(ARTIFACT_REFERENCE_PREFIX) {
        return parse_artifact(&fields, path);
    }
    if is_skills_path(path) {
        return parse_skills(&fields, path);
    }
    if is_history_path(path) {
        return parse_history(&fields, path);
    }
    if path.starts_with(READ_SCHEME_PREFIX) {
        return Err(ReadPathError::InvalidScheme);
    }
    parse_http_resource(&fields, path)
}

/// 去掉零值后真正携带的可选字段。
///
/// 模型侧 schema 要求每个字段都出现，部分模型不传 `null` 而用零值占位；空白
/// `question`、`wait: 0` 与空数组因此都等同于缺省，各 path 只校验有内容的值。
struct PresentFields<'a> {
    question: Option<&'a str>,
    attachments: Option<&'a [String]>,
    allowed_domains: Option<&'a [String]>,
    wait: Option<u64>,
}

impl<'a> PresentFields<'a> {
    fn of(input: &'a ReadInput) -> Self {
        let body = input.body.as_ref();
        Self {
            question: body
                .and_then(|body| body.question.as_deref())
                .filter(|text| !text.trim().is_empty()),
            attachments: body
                .and_then(|body| body.attachments.as_deref())
                .filter(|values| !values.is_empty()),
            allowed_domains: body
                .and_then(|body| body.allowed_domains.as_deref())
                .filter(|values| !values.is_empty()),
            wait: body
                .and_then(|body| body.wait)
                .filter(|&seconds| seconds != 0),
        }
    }
}

fn parse_search(fields: &PresentFields) -> Result<ReadTarget, ReadPathError> {
    let query = required_question(
        fields,
        "`stravia://search`",
        "set body.question to the plain-text search text",
    )?;
    if query.len() > MAX_SEARCH_TEXT_BYTES {
        return Err(ReadPathError::QuestionTooLarge);
    }
    reject_field(
        fields.attachments,
        "attachments",
        SEARCH_TARGET,
        "attachments only apply to media turn continuations",
    )?;
    reject_field(
        fields.wait,
        "wait",
        SEARCH_TARGET,
        "a search returns its report directly",
    )?;
    let allowed_domains = parse_allowed_domains(fields.allowed_domains)?;
    Ok(ReadTarget::Search(SearchTarget {
        query,
        allowed_domains,
    }))
}

fn parse_turn_path(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let rest = &path[TURN_REFERENCE_PREFIX.len()..];
    if is_search_source_candidate(rest) {
        return parse_search_source(fields, path);
    }
    parse_continuation(fields, path)
}

fn is_search_source_candidate(rest: &str) -> bool {
    let Some((_, suffix)) = rest.split_once('/') else {
        return false;
    };
    suffix == "sources"
        || suffix.starts_with("sources/")
        || suffix.starts_with("sources:")
        || suffix.starts_with("sources?")
        || suffix.starts_with("sources#")
}

fn parse_search_source(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    if path.contains('?') || path.contains('#') {
        return Err(ReadPathError::InvalidSearchSourceReference);
    }
    let (address, selectors) = split_selectors(path, Some(TURN_REFERENCE_PREFIX.len()))?;
    let rest = &address[TURN_REFERENCE_PREFIX.len()..];
    let mut segments = rest.split('/');
    let (Some(turn_id), Some("sources"), Some(ordinal_raw), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(ReadPathError::InvalidSearchSourceReference);
    };
    if let Some((_, token)) = ordinal_raw.rsplit_once(':') {
        if !token.is_empty()
            && token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b',' | b'-' | b'+'))
        {
            parse_line_selections(token)?;
        }
        return Err(ReadPathError::InvalidSearchSourceReference);
    }
    if !is_stable_id(turn_id) {
        return Err(ReadPathError::InvalidSearchSourceReference);
    }
    let ordinal = parse_source_ordinal(ordinal_raw)?;
    reject_resource_fields(fields)?;
    let options = finish_resource_options(fields, selectors, false)?;
    Ok(ReadTarget::SearchSource(SearchSourcePath {
        turn_path: format!("{TURN_REFERENCE_PREFIX}{turn_id}"),
        ordinal,
        options,
    }))
}

fn parse_source_ordinal(segment: &str) -> Result<u32, ReadPathError> {
    if segment.is_empty()
        || segment.starts_with('0')
        || !segment.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ReadPathError::InvalidSearchSourceReference);
    }
    segment
        .parse()
        .map_err(|_| ReadPathError::InvalidSearchSourceReference)
}

fn parse_continuation(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let id = &path[TURN_REFERENCE_PREFIX.len()..];
    if !is_stable_id(id) {
        return Err(ReadPathError::InvalidTurnReference);
    }
    let question = required_question(
        fields,
        "a `stravia://turns/<turn-id>` continuation",
        "set body.question to the follow-up text",
    )?;
    let attachments = parse_attachments(fields.attachments)?;
    reject_field(
        fields.wait,
        "wait",
        CONTINUATION_TARGET,
        "a turn continuation completes inline",
    )?;
    let allowed_domains = parse_allowed_domains(fields.allowed_domains)?;
    Ok(ReadTarget::Continuation(ContinuationTarget {
        turn_path: path.to_owned(),
        question,
        attachments,
        allowed_domains,
    }))
}

fn parse_tool_execution(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let rest = &path[TOOL_EXECUTION_PREFIX.len()..];
    if let Some((_, parameters)) = rest.split_once('?') {
        if parameters.starts_with("wait") {
            return Err(ReadPathError::LegacyWaitParameter);
        }
    }
    let (id, suffix) = rest
        .split_once('?')
        .map_or((rest, None), |(id, parameters)| (id, Some(parameters)));
    if suffix.is_some() || !is_stable_id(id) {
        return Err(ReadPathError::InvalidToolExecutionReference);
    }
    reject_field(
        fields.question,
        "question",
        TOOL_EXECUTION_TARGET,
        "read it with wait for status and the original result",
    )?;
    reject_field(
        fields.attachments,
        "attachments",
        TOOL_EXECUTION_TARGET,
        "attachments only apply to media turn continuations",
    )?;
    reject_field(
        fields.allowed_domains,
        "allowed_domains",
        TOOL_EXECUTION_TARGET,
        "allowed_domains only applies to search and turn continuations",
    )?;
    Ok(ReadTarget::ToolExecution(ToolExecutionPath {
        id: id.to_owned(),
        wait_seconds: fields.wait.unwrap_or(0),
    }))
}

const SKILLS_ROOT: &str = "stravia://skills";

/// 包括错误的路径和选择器，供执行方在返回语法错误之前检查范围。
pub fn is_skills_path(path: &str) -> bool {
    path.strip_prefix(SKILLS_ROOT)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', ':', '?', '#']))
}

fn parse_skills(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let invalid = ReadPathError::InvalidInput {
        message: "Use stravia://skills[/<slug>[/<relative-file>[:selector]]] without body fields",
    };
    reject_resource_fields(fields)?;
    if fields.question.is_some() {
        return Err(invalid);
    }
    let mut target = SkillPath {
        slug: None,
        path: None,
        options: ReadOptions::default(),
    };
    if path != SKILLS_ROOT {
        let Some(rest) = path
            .strip_prefix(SKILLS_ROOT)
            .and_then(|s| s.strip_prefix('/'))
        else {
            return Err(invalid);
        };
        let (slug, file) = rest
            .split_once('/')
            .map_or((rest, None), |(s, f)| (s, Some(f)));
        if !valid_skill_slug(slug) {
            return Err(invalid);
        }
        target.slug = Some(slug.to_owned());
        if let Some(file) = file {
            let (name, selectors) = split_selectors(file, Some(0))?;
            if !valid_skill_path(&name) {
                return Err(invalid);
            }
            target.path = Some(name);
            target.options = finish_resource_options(fields, selectors, true)?;
        }
    }
    Ok(ReadTarget::Skills(target))
}

fn parse_artifact(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    if path.contains('?') || path.contains('#') {
        return Err(ReadPathError::LegacyOptionsSyntax);
    }
    let floor = ARTIFACT_REFERENCE_PREFIX.len();
    let (url, selectors) = split_selectors(path, Some(floor))?;
    if !is_artifact_reference(&url) {
        return Err(ReadPathError::InvalidArtifactReference {
            reason: "identity must be a valid artifact ID after `stravia://artifacts/`; append options as `:` selectors such as :raw, :download or :1-50",
        });
    }
    reject_resource_fields(fields)?;
    let options = finish_resource_options(fields, selectors, true)?;
    Ok(ReadTarget::Resource(ResourcePath { url, options }))
}

fn parse_http_resource(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let (url, selectors) = split_selectors(path, http_authority_floor(path))?;
    if url
        .split_once('#')
        .is_some_and(|(_, fragment)| fragment.starts_with(LEGACY_OPTIONS_FRAGMENT_PREFIX))
    {
        return Err(ReadPathError::LegacyOptionsSyntax);
    }
    validate_http_url(&url)?;
    reject_resource_fields(fields)?;
    let options = finish_resource_options(fields, selectors, false)?;
    Ok(ReadTarget::Resource(ResourcePath { url, options }))
}

/// path 以 `stravia://history` 开头且其后为结尾、`/` 或 `:` 时属于历史回看。
///
/// Core 在解析前用它判断执行范围，未获授权时任何历史写法（包括错误写法）都得到
/// 同一个错误，不暴露语法细节。
pub fn is_history_path(path: &str) -> bool {
    path.strip_prefix(HISTORY_SCHEME_PATH)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', ':']))
}

const HISTORY_TARGET: &str = "a `stravia://history/` path";
const HISTORY_FORMS: &str = "use `stravia://history/`, `stravia://history/<root-id>/`, `stravia://history/<root-id>/<interaction-id>` or `stravia://history/<root-id>/<interaction-id>/tools/<n>`";

fn history_error(reason: &'static str) -> ReadPathError {
    ReadPathError::InvalidHistoryPath { reason }
}

fn parse_history(fields: &PresentFields, path: &str) -> Result<ReadTarget, ReadPathError> {
    let (address, selectors) = split_selectors(path, Some(HISTORY_ROOT.len()))?;
    let Some(rest) = address.strip_prefix(HISTORY_ROOT) else {
        return Err(history_error(
            "the history root is the directory `stravia://history/`; directories end with `/`",
        ));
    };
    if let Some((_, token)) = rest.rsplit_once(':') {
        // 选择器剥离在第一个不合语法的 token 处停止；形似行范围时给出行范围本身的错误。
        if !token.is_empty()
            && token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b',' | b'-' | b'+'))
        {
            parse_line_selections(token)?;
        }
        return Err(history_error(
            "unknown `:` selector; files accept line ranges such as :41-58 or :cursor=<cursor>, directories accept only :cursor=<cursor>",
        ));
    }
    let segments: Vec<&str> = rest.split('/').collect();
    let node = match segments.as_slice() {
        [""] => HistoryNode::Root,
        [_] => {
            return Err(history_error(
                "a chain is a directory; end it with `/`: `stravia://history/<root-id>/`",
            ));
        }
        [root, ""] => HistoryNode::Chain {
            root_id: history_id(root)?,
        },
        [root, interaction] => HistoryNode::Transcript {
            root_id: history_id(root)?,
            interaction_id: history_id(interaction)?,
        },
        [_, _, ""] => {
            return Err(history_error(
                "a transcript is a file; remove the trailing `/`: `stravia://history/<root-id>/<interaction-id>`",
            ));
        }
        [root, interaction, "tools", index] if !index.is_empty() => HistoryNode::Tool {
            root_id: history_id(root)?,
            interaction_id: history_id(interaction)?,
            index: tool_index(index)?,
        },
        [_, _, "tools"] | [_, _, "tools", ""] | [_, _, "tools", _, ""] => {
            return Err(history_error(
                "a tool call is a file numbered from 1 without a trailing `/`: `stravia://history/<root-id>/<interaction-id>/tools/<n>`",
            ));
        }
        _ => return Err(history_error(HISTORY_FORMS)),
    };
    if selectors.raw || selectors.download {
        return Err(history_error(
            "`:raw` and `:download` do not apply to history; files accept line ranges such as :41-58 or :cursor=<cursor>",
        ));
    }
    if matches!(node, HistoryNode::Root | HistoryNode::Chain { .. }) && selectors.lines.is_some() {
        return Err(history_error(
            "directories accept only :cursor=<cursor>; read a transcript or tool file for line ranges",
        ));
    }
    if selectors.lines.is_some() && selectors.cursor.is_some() {
        return Err(ReadPathError::ConflictingOptions {
            reason: "cursor cannot be combined with other options; remove the :cursor selector or remove the other selectors and body.question",
        });
    }
    let question = match fields.question {
        None => None,
        Some(text) if text.len() > MAX_SEARCH_TEXT_BYTES => {
            return Err(ReadPathError::QuestionTooLarge);
        }
        Some(text) => Some(text.to_owned()),
    };
    if question.is_some() {
        if matches!(node, HistoryNode::Tool { .. }) {
            return Err(ReadPathError::FieldNotAllowed {
                field: "question",
                target: "a history tool file",
                hint: "tool results are not indexed; search a root, chain directory or transcript, then read the linked `tools/<n>` file",
            });
        }
        if selectors.lines.is_some() {
            return Err(ReadPathError::ConflictingOptions {
                reason: "body.question cannot be combined with line ranges; remove the line selector, search first, then read the returned `path:L-M`",
            });
        }
        if selectors.cursor.is_some() {
            return Err(ReadPathError::ConflictingOptions {
                reason: "a search cursor already carries its question; remove body.question or set it to null, or start a new search without the cursor selector",
            });
        }
    }
    reject_field(
        fields.attachments,
        "attachments",
        HISTORY_TARGET,
        "attachments only apply to media turn continuations",
    )?;
    reject_field(
        fields.allowed_domains,
        "allowed_domains",
        HISTORY_TARGET,
        "allowed_domains only applies to search and turn continuations",
    )?;
    reject_field(
        fields.wait,
        "wait",
        HISTORY_TARGET,
        "history reads return immediately",
    )?;
    Ok(ReadTarget::History(HistoryPath {
        node,
        lines: selectors.lines,
        cursor: selectors.cursor,
        question,
    }))
}

/// 历史 id 段：1 到 [`MAX_HISTORY_ID_LEN`] 字节的 `[A-Za-z0-9_-]`。
fn history_id(segment: &str) -> Result<String, ReadPathError> {
    if segment.is_empty()
        || segment.len() > MAX_HISTORY_ID_LEN
        || !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(history_error(
            "copy `<root-id>` and `<interaction-id>` exactly from a history listing",
        ));
    }
    Ok(segment.to_owned())
}

/// 工具编号只接受不带前导零的十进制正整数，保证每次调用只有一个规范路径。
fn tool_index(segment: &str) -> Result<u32, ReadPathError> {
    let invalid = || {
        history_error(
            "tool calls are numbered from 1 without leading zeros, as linked from the transcript: `/tools/1`",
        )
    };
    if segment.starts_with('0') || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    segment.parse().map_err(|_| invalid())
}

/// 资源 path 不接受的字段。
fn reject_resource_fields(fields: &PresentFields) -> Result<(), ReadPathError> {
    reject_field(
        fields.attachments,
        "attachments",
        RESOURCE_TARGET,
        "attachments only apply to media turn continuations",
    )?;
    reject_field(
        fields.allowed_domains,
        "allowed_domains",
        RESOURCE_TARGET,
        "allowed_domains only applies to search and turn continuations",
    )?;
    reject_field(
        fields.wait,
        "wait",
        RESOURCE_TARGET,
        "use a `stravia://tool-executions/<id>` path with wait for status",
    )
}

fn finish_resource_options(
    fields: &PresentFields,
    selectors: SelectorSet,
    is_artifact: bool,
) -> Result<ReadOptions, ReadPathError> {
    if selectors.cursor.is_some() && !is_artifact {
        return Err(ReadPathError::ConflictingOptions {
            reason: "cursor is only valid on an Artifact Reference; remove the :cursor selector or use an Artifact Reference",
        });
    }
    let question = fields.question.map(str::to_owned);
    if selectors.raw && question.is_some() {
        return Err(ReadPathError::ConflictingOptions {
            reason: "raw cannot be combined with body.question; remove the :raw selector or remove body.question or set it to null",
        });
    }
    if selectors.download
        && (question.is_some()
            || selectors.raw
            || selectors.lines.is_some()
            || selectors.cursor.is_some())
    {
        return Err(ReadPathError::ConflictingOptions {
            reason: "download cannot be combined with other options; remove the :download selector or remove the other selectors and body.question",
        });
    }
    if selectors.cursor.is_some()
        && (question.is_some() || selectors.raw || selectors.lines.is_some())
    {
        return Err(ReadPathError::ConflictingOptions {
            reason: "cursor cannot be combined with other options; remove the :cursor selector or remove the other selectors and body.question",
        });
    }
    Ok(ReadOptions {
        question,
        raw: selectors.raw,
        download: selectors.download,
        lines: selectors.lines,
        cursor: selectors.cursor,
    })
}

const SEARCH_TARGET: &str = "`stravia://search`";
const CONTINUATION_TARGET: &str = "a `stravia://turns/<turn-id>` continuation";
const TOOL_EXECUTION_TARGET: &str = "a `stravia://tool-executions/<id>` path";
const RESOURCE_TARGET: &str = "a resource path";

fn required_question(
    fields: &PresentFields,
    target: &'static str,
    hint: &'static str,
) -> Result<String, ReadPathError> {
    fields
        .question
        .map(str::to_owned)
        .ok_or(ReadPathError::MissingField {
            field: "question",
            target,
            hint,
        })
}

/// 有内容的字段出现在不接受它的 path 上时报错。
fn reject_field<T>(
    field_value: Option<T>,
    field: &'static str,
    target: &'static str,
    hint: &'static str,
) -> Result<(), ReadPathError> {
    match field_value {
        Some(_) => Err(ReadPathError::FieldNotAllowed {
            field,
            target,
            hint,
        }),
        None => Ok(()),
    }
}

fn parse_allowed_domains(domains: Option<&[String]>) -> Result<Option<Vec<String>>, ReadPathError> {
    let Some(domains) = domains else {
        return Ok(None);
    };
    if domains.len() > MAX_ALLOWED_DOMAINS {
        return Err(ReadPathError::TooManyAllowedDomains {
            count: domains.len(),
        });
    }
    let normalized =
        normalize_domains(domains.to_vec()).map_err(|_| ReadPathError::InvalidAllowedDomains)?;
    if normalized.is_empty() {
        return Err(ReadPathError::InvalidAllowedDomains);
    }
    Ok(Some(normalized))
}

fn parse_attachments(attachments: Option<&[String]>) -> Result<Vec<String>, ReadPathError> {
    let Some(attachments) = attachments else {
        return Ok(Vec::new());
    };
    let mut seen = std::collections::HashSet::with_capacity(attachments.len());
    for attachment in attachments {
        if !is_attachment(attachment) {
            return Err(ReadPathError::InvalidAttachment);
        }
        if !seen.insert(attachment.as_str()) {
            return Err(ReadPathError::DuplicateAttachment);
        }
    }
    Ok(attachments.to_vec())
}

fn is_attachment(attachment: &str) -> bool {
    if attachment.starts_with(ARTIFACT_REFERENCE_PREFIX) {
        return is_artifact_reference(attachment);
    }
    let Ok(parsed) = url::Url::parse(attachment) else {
        return false;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    if parsed.host_str().is_none_or(|host| host.is_empty()) {
        return false;
    }
    if parsed.host_str() == Some("stravia") && parsed.path().starts_with("/artifact/") {
        return false;
    }
    !parsed
        .fragment()
        .is_some_and(|fragment| fragment.starts_with(LEGACY_OPTIONS_FRAGMENT_PREFIX))
}

fn is_stable_id(id: &str) -> bool {
    stravia_runtime_contract::identifier::is_accepted_llm_id(id)
}

/// 校验裸 Artifact 身份：新 7 词紧凑 CamelCase ID 或短期双读的旧 55 位小写 base26 编码。
fn is_artifact_reference(url: &str) -> bool {
    url.strip_prefix(ARTIFACT_REFERENCE_PREFIX)
        .is_some_and(stravia_runtime_contract::identifier::is_accepted_artifact_id)
}

fn validate_http_url(url: &str) -> Result<(), ReadPathError> {
    let parsed = url::Url::parse(url).map_err(|_| ReadPathError::InvalidUrl)?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ReadPathError::InvalidScheme);
    }
    if parsed.host_str().is_none_or(|host| host.is_empty())
        || (parsed.host_str() == Some("stravia") && parsed.path().starts_with("/artifact/"))
    {
        return Err(ReadPathError::InvalidScheme);
    }
    Ok(())
}

/// HTTP(S) 选择器剥离底线：`scheme://` 之后第一个 `/`、`?` 或 `#` 的字节位置。
///
/// 没有该字符时返回 `None`，整段按 URL 处理，端口里的 `:` 不会被剥离。
fn http_authority_floor(path: &str) -> Option<usize> {
    let (scheme, rest) = path.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let base = scheme.len() + "://".len();
    rest.find(['/', '?', '#']).map(|index| base + index)
}

#[derive(Default)]
struct SelectorSet {
    raw: bool,
    download: bool,
    cursor: Option<String>,
    lines: Option<Vec<LineSelection>>,
}

enum Selector {
    Raw,
    Download,
    Cursor(String),
    Lines(Vec<LineSelection>),
}

/// 从 path 末尾自右向左剥离 `:` 选择器。
///
/// `floor` 是允许出现选择器冒号的最小字节位置；`None` 表示不剥离。token 严格符合
/// 语法才剥离，否则停止，剩余部分按字面返回。
fn split_selectors(
    path: &str,
    floor: Option<usize>,
) -> Result<(String, SelectorSet), ReadPathError> {
    let Some(floor) = floor else {
        return Ok((path.to_owned(), SelectorSet::default()));
    };
    let mut end = path.len();
    let mut selectors = SelectorSet::default();
    while let Some(colon) = path[..end].rfind(':') {
        if colon < floor {
            break;
        }
        let Some(selector) = classify_selector(&path[colon + 1..end]) else {
            break;
        };
        match selector {
            Selector::Raw => {
                if selectors.raw {
                    return Err(ReadPathError::DuplicateSelector { selector: "raw" });
                }
                selectors.raw = true;
            }
            Selector::Download => {
                if selectors.download {
                    return Err(ReadPathError::DuplicateSelector {
                        selector: "download",
                    });
                }
                selectors.download = true;
            }
            Selector::Cursor(cursor) => {
                if selectors.cursor.is_some() {
                    return Err(ReadPathError::DuplicateSelector { selector: "cursor" });
                }
                selectors.cursor = Some(cursor);
            }
            Selector::Lines(lines) => {
                if selectors.lines.is_some() {
                    return Err(ReadPathError::InvalidLineSelection {
                        reason: "combine line ranges with commas, e.g. :1-50,90-100",
                    });
                }
                selectors.lines = Some(lines);
            }
        }
        end = colon;
    }
    Ok((path[..end].to_owned(), selectors))
}

fn classify_selector(token: &str) -> Option<Selector> {
    match token {
        "raw" => return Some(Selector::Raw),
        "download" => return Some(Selector::Download),
        _ => {}
    }
    if let Some(cursor) = token.strip_prefix("cursor=") {
        if !cursor.is_empty()
            && cursor
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Some(Selector::Cursor(cursor.to_owned()));
        }
        return None;
    }
    if token.is_empty() {
        return None;
    }
    parse_line_selections(token).ok().map(Selector::Lines)
}

/// 解析行范围：`N`、`N-M`、`N+K`、`-K`，逗号分隔多段。
///
/// 全部 1-based 正数、checked 运算、最多 [`MAX_LINE_SELECTIONS`] 段；按源顺序排序并
/// 合并相邻/重叠区间，多个 `Last` 合并为最大计数。
fn parse_line_selections(text: &str) -> Result<Vec<LineSelection>, ReadPathError> {
    let segments = text.split(',');
    let count = segments.clone().take(MAX_LINE_SELECTIONS + 1).count();
    if count > MAX_LINE_SELECTIONS {
        return Err(ReadPathError::InvalidLineSelection {
            reason: "at most 16 segments are allowed",
        });
    }
    let mut absolutes: Vec<(u64, Option<u64>)> = Vec::with_capacity(count);
    let mut last: Option<u64> = None;
    for segment in segments {
        if segment.is_empty() {
            return Err(ReadPathError::InvalidLineSelection {
                reason: "segments must not be empty",
            });
        }
        if let Some(count) = segment.strip_prefix('-') {
            let count = parse_line_number(count)?;
            last = Some(match last {
                Some(previous) => previous.max(count),
                None => count,
            });
            continue;
        }
        if let Some((start_raw, count_raw)) = segment.split_once('+') {
            let start = parse_line_number(start_raw)?;
            let count = parse_line_number(count_raw)?;
            let end = start
                .checked_add(count - 1)
                .ok_or(ReadPathError::InvalidLineSelection {
                    reason: "line range arithmetic overflows",
                })?;
            absolutes.push((start, Some(end)));
            continue;
        }
        if let Some((start_raw, end_raw)) = segment.split_once('-') {
            let start = parse_line_number(start_raw)?;
            let end = parse_line_number(end_raw)?;
            if end < start {
                return Err(ReadPathError::InvalidLineSelection {
                    reason: "range start must not exceed end",
                });
            }
            absolutes.push((start, Some(end)));
            continue;
        }
        let start = parse_line_number(segment)?;
        absolutes.push((start, None));
    }
    absolutes.sort_unstable();
    let mut merged: Vec<(u64, Option<u64>)> = Vec::with_capacity(absolutes.len());
    for (start, end) in absolutes {
        if let Some((_, last_end)) = merged.last_mut() {
            let touches = match *last_end {
                None => true,
                Some(previous_end) => start <= previous_end.saturating_add(1),
            };
            if touches {
                *last_end = match (*last_end, end) {
                    (Some(previous_end), Some(end)) => Some(previous_end.max(end)),
                    _ => None,
                };
                continue;
            }
        }
        merged.push((start, end));
    }
    let mut selections: Vec<LineSelection> = merged
        .into_iter()
        .map(|(start, end)| match end {
            None => LineSelection::From(start),
            Some(end) => LineSelection::Inclusive { start, end },
        })
        .collect();
    if let Some(count) = last {
        selections.push(LineSelection::Last(count));
    }
    Ok(selections)
}

fn parse_line_number(text: &str) -> Result<u64, ReadPathError> {
    let invalid = || ReadPathError::InvalidLineSelection {
        reason: "line numbers and counts must be 1-based positive integers",
    };
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let number: u64 = text.parse().map_err(|_| invalid())?;
    if number == 0 {
        return Err(invalid());
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read_input(path: &str) -> ReadInput {
        ReadInput {
            path: path.to_owned(),
            body: Some(ReadBody::default()),
        }
    }

    fn with_question(path: &str, question: &str) -> ReadInput {
        ReadInput {
            body: Some(ReadBody {
                question: Some(question.to_owned()),
                ..ReadBody::default()
            }),
            ..read_input(path)
        }
    }

    fn parse(path: &str) -> Result<ReadTarget, ReadPathError> {
        parse_read_input(&read_input(path))
    }

    #[test]
    fn skills_paths_and_selectors() {
        for path in ["stravia://skills", "stravia://skills/demo"] {
            assert!(matches!(parse(path), Ok(ReadTarget::Skills(_))));
        }
        for suffix in [":raw", ":download", ":cursor=YWJj", ":1-3"] {
            let ReadTarget::Skills(target) =
                parse(&format!("stravia://skills/demo/docs/a.md{suffix}")).unwrap()
            else {
                panic!()
            };
            assert_eq!(target.path.as_deref(), Some("docs/a.md"));
            assert_ne!(target.options, ReadOptions::default());
        }
        for bad in [
            "",
            "../x",
            "demo//a",
            "demo/../x",
            "demo/x/..",
            "demo/%2e%2e/x",
            "demo/C:/x",
            r"demo/a\b",
            "demo:raw",
            "demo/x:bad",
        ] {
            assert!(parse(&format!("stravia://skills/{bad}")).is_err(), "{bad}");
        }
    }

    fn artifact_path() -> String {
        format!(
            "{ARTIFACT_REFERENCE_PREFIX}{}",
            "a".repeat(ARTIFACT_DIGEST_LEN)
        )
    }

    fn turn_path() -> String {
        format!("{TURN_REFERENCE_PREFIX}{}", "t".repeat(TURN_ID_LEN))
    }

    fn tool_execution_path() -> String {
        format!("{TOOL_EXECUTION_PREFIX}{}", "e".repeat(TURN_ID_LEN))
    }

    fn resource(url: &str, options: ReadOptions) -> ReadTarget {
        ReadTarget::Resource(ResourcePath {
            url: url.to_owned(),
            options,
        })
    }

    #[test]
    fn search_requires_question_and_normalizes_domains() {
        assert_eq!(
            parse_read_input(&with_question(SEARCH_PATH, "rust async")).unwrap(),
            ReadTarget::Search(SearchTarget {
                query: "rust async".into(),
                allowed_domains: None,
            })
        );
        assert!(matches!(
            parse(SEARCH_PATH).unwrap_err(),
            ReadPathError::MissingField {
                field: "question",
                ..
            }
        ));
        assert!(parse_read_input(&with_question(
            SEARCH_PATH,
            &"a".repeat(MAX_SEARCH_TEXT_BYTES)
        ))
        .is_ok());
        assert_eq!(
            parse_read_input(&with_question(
                SEARCH_PATH,
                &"a".repeat(MAX_SEARCH_TEXT_BYTES + 1)
            ))
            .unwrap_err(),
            ReadPathError::QuestionTooLarge
        );

        let mut domains = with_question(SEARCH_PATH, "q");
        domains.body.as_mut().unwrap().allowed_domains = Some(vec![
            "Docs.RS".into(),
            "docs.rs.".into(),
            "example.com".into(),
        ]);
        assert_eq!(
            parse_read_input(&domains).unwrap(),
            ReadTarget::Search(SearchTarget {
                query: "q".into(),
                allowed_domains: Some(vec!["docs.rs".into(), "example.com".into()]),
            })
        );
        domains.body.as_mut().unwrap().allowed_domains = Some(vec!["docs.rs/path".into()]);
        assert_eq!(
            parse_read_input(&domains).unwrap_err(),
            ReadPathError::InvalidAllowedDomains
        );
        domains.body.as_mut().unwrap().allowed_domains = Some(vec![" ".into()]);
        assert_eq!(
            parse_read_input(&domains).unwrap_err(),
            ReadPathError::InvalidAllowedDomains
        );
        domains.body.as_mut().unwrap().allowed_domains = Some(
            (0..=MAX_ALLOWED_DOMAINS)
                .map(|index| format!("docs{index}.rs"))
                .collect(),
        );
        assert!(matches!(
            parse_read_input(&domains).unwrap_err(),
            ReadPathError::TooManyAllowedDomains { .. }
        ));
    }

    #[test]
    fn search_path_is_exact_and_empty_attachments_equal_absent() {
        for suffix in [":raw", "?q=x", "/extra", "#frag"] {
            assert!(
                matches!(
                    parse_read_input(&with_question(&format!("{SEARCH_PATH}{suffix}"), "q"))
                        .unwrap_err(),
                    ReadPathError::UnexpectedSuffix { .. }
                ),
                "{suffix}"
            );
        }
        let mut input = with_question(SEARCH_PATH, "q");
        input.body.as_mut().unwrap().attachments = Some(Vec::new());
        assert!(parse_read_input(&input).is_ok());
    }

    /// 严格 schema 要求字段全部出现；不传 `null` 的模型用零值占位，零值必须等同缺省。
    #[test]
    fn zero_value_fields_equal_absent_fields() {
        let zeroed = |path: &str| ReadInput {
            path: path.to_owned(),
            body: Some(ReadBody {
                question: Some(" \t ".into()),
                attachments: Some(Vec::new()),
                allowed_domains: Some(Vec::new()),
                wait: Some(0),
            }),
        };
        for path in [
            "stravia://history/".to_owned(),
            "stravia://history/r/i/tools/1".to_owned(),
            tool_execution_path(),
            format!("{}:raw", artifact_path()),
            "https://example.com/a:raw".to_owned(),
        ] {
            assert_eq!(parse_read_input(&zeroed(&path)), parse(&path), "{path}");
        }
        for path in [SEARCH_PATH.to_owned(), turn_path()] {
            assert!(
                matches!(
                    parse_read_input(&zeroed(&path)).unwrap_err(),
                    ReadPathError::MissingField {
                        field: "question",
                        ..
                    }
                ),
                "{path}"
            );
            let mut asked = zeroed(&path);
            asked.body.as_mut().unwrap().question = Some("q".into());
            assert_eq!(
                parse_read_input(&asked),
                parse_read_input(&with_question(&path, "q")),
                "{path}"
            );
        }
    }

    #[test]
    fn continuation_requires_question_and_validates_attachments() {
        let path = turn_path();
        let mut follow_up = with_question(&path, "what changed?");
        follow_up.body.as_mut().unwrap().attachments =
            Some(vec![artifact_path(), "https://example.com/a.png".into()]);
        follow_up.body.as_mut().unwrap().allowed_domains = Some(vec!["Docs.RS".into()]);
        assert_eq!(
            parse_read_input(&follow_up).unwrap(),
            ReadTarget::Continuation(ContinuationTarget {
                turn_path: path.clone(),
                question: "what changed?".into(),
                attachments: vec![artifact_path(), "https://example.com/a.png".into()],
                allowed_domains: Some(vec!["docs.rs".into()]),
            })
        );

        let mut empty = with_question(&path, "q");
        empty.body.as_mut().unwrap().attachments = Some(Vec::new());
        assert_eq!(
            parse_read_input(&empty).unwrap(),
            ReadTarget::Continuation(ContinuationTarget {
                turn_path: path.clone(),
                question: "q".into(),
                attachments: Vec::new(),
                allowed_domains: None,
            })
        );

        assert!(matches!(
            parse(&path).unwrap_err(),
            ReadPathError::MissingField {
                field: "question",
                ..
            }
        ));

        let digest = "a".repeat(ARTIFACT_DIGEST_LEN);
        for attachment in [
            "sa:abc".to_owned(),
            "relative/path".to_owned(),
            "ftp://example.com/a.png".to_owned(),
            format!(
                "{ARTIFACT_REFERENCE_PREFIX}{}",
                "A".repeat(ARTIFACT_DIGEST_LEN)
            ),
            format!("{ARTIFACT_REFERENCE_PREFIX}{digest}:download"),
            format!("{ARTIFACT_REFERENCE_PREFIX}{digest}?question=q"),
            format!("https://stravia/artifact/{digest}"),
            "https://example.com/a#stravia?raw=1".to_owned(),
            turn_path(),
        ] {
            let mut input = with_question(&path, "q");
            input.body.as_mut().unwrap().attachments = Some(vec![attachment.clone()]);
            assert_eq!(
                parse_read_input(&input).unwrap_err(),
                ReadPathError::InvalidAttachment,
                "{attachment}"
            );
        }

        // 附件按字面值处理：URL 末尾的选择器形态不被剥离，也不算无效。
        let mut literal = with_question(&path, "q");
        literal.body.as_mut().unwrap().attachments = Some(vec!["https://example.com/a:raw".into()]);
        assert!(parse_read_input(&literal).is_ok());

        let mut duplicate = with_question(&path, "q");
        duplicate.body.as_mut().unwrap().attachments = Some(vec![artifact_path(), artifact_path()]);
        assert_eq!(
            parse_read_input(&duplicate).unwrap_err(),
            ReadPathError::DuplicateAttachment
        );
    }

    #[test]
    fn continuation_path_is_exact_and_rejects_wait() {
        let id = "a".repeat(TURN_ID_LEN);
        for path in [
            format!("{TURN_REFERENCE_PREFIX}{}", "a".repeat(TURN_ID_LEN - 1)),
            format!("{TURN_REFERENCE_PREFIX}{}", "A".repeat(TURN_ID_LEN)),
            format!("{TURN_REFERENCE_PREFIX}{id}:raw"),
            format!("{TURN_REFERENCE_PREFIX}{id}?x=1"),
            format!("{TURN_REFERENCE_PREFIX}{id}#frag"),
        ] {
            assert_eq!(
                parse_read_input(&with_question(&path, "q")).unwrap_err(),
                ReadPathError::InvalidTurnReference,
                "{path}"
            );
        }
        let mut wait = with_question(&turn_path(), "q");
        wait.body.as_mut().unwrap().wait = Some(1);
        assert!(matches!(
            parse_read_input(&wait).unwrap_err(),
            ReadPathError::FieldNotAllowed { field: "wait", .. }
        ));
    }

    #[test]
    fn tool_execution_takes_wait_from_the_field() {
        let path = tool_execution_path();
        let id = "e".repeat(TURN_ID_LEN);
        assert_eq!(
            parse(&path).unwrap(),
            ReadTarget::ToolExecution(ToolExecutionPath {
                id: id.clone(),
                wait_seconds: 0,
            })
        );
        for wait in [0, 61, u64::MAX] {
            let mut input = read_input(&path);
            input.body.as_mut().unwrap().wait = Some(wait);
            assert_eq!(
                parse_read_input(&input).unwrap(),
                ReadTarget::ToolExecution(ToolExecutionPath {
                    id: id.clone(),
                    wait_seconds: wait,
                })
            );
        }
        let mut empty_attachments = read_input(&path);
        empty_attachments.body.as_mut().unwrap().attachments = Some(Vec::new());
        assert!(parse_read_input(&empty_attachments).is_ok());

        for suffix in ["?wait=61", "?wait=", "?wait"] {
            assert_eq!(
                parse(&format!("{path}{suffix}")).unwrap_err(),
                ReadPathError::LegacyWaitParameter,
                "{suffix}"
            );
        }
        for suffix in ["#frag", ":download", "?other=1", "/extra"] {
            assert_eq!(
                parse(&format!("{path}{suffix}")).unwrap_err(),
                ReadPathError::InvalidToolExecutionReference,
                "{suffix}"
            );
        }
        for id in [
            "a",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaa1",
        ] {
            assert_eq!(
                parse(&format!("{TOOL_EXECUTION_PREFIX}{id}")).unwrap_err(),
                ReadPathError::InvalidToolExecutionReference,
                "{id}"
            );
        }
    }

    #[test]
    fn field_matrix_rejects_fields_outside_each_path_kind() {
        type Setter = fn(&mut ReadInput);
        let attachments: Setter =
            |input| input.body.as_mut().unwrap().attachments = Some(vec![artifact_path()]);
        let domains: Setter =
            |input| input.body.as_mut().unwrap().allowed_domains = Some(vec!["docs.rs".into()]);
        let wait: Setter = |input| input.body.as_mut().unwrap().wait = Some(1);
        let question: Setter = |input| input.body.as_mut().unwrap().question = Some("q".into());
        let http = "https://example.com/a".to_owned();
        let cases: Vec<(String, bool, Setter, &str)> = vec![
            (SEARCH_PATH.to_owned(), true, attachments, "attachments"),
            (SEARCH_PATH.to_owned(), true, wait, "wait"),
            (turn_path(), true, wait, "wait"),
            (tool_execution_path(), false, question, "question"),
            (tool_execution_path(), false, attachments, "attachments"),
            (tool_execution_path(), false, domains, "allowed_domains"),
            (artifact_path(), false, attachments, "attachments"),
            (artifact_path(), false, domains, "allowed_domains"),
            (artifact_path(), false, wait, "wait"),
            (http.clone(), false, attachments, "attachments"),
            (http.clone(), false, domains, "allowed_domains"),
            (http, false, wait, "wait"),
        ];
        for (path, needs_question, set, field) in cases {
            let mut input = read_input(&path);
            if needs_question {
                input.body.as_mut().unwrap().question = Some("q".into());
            }
            set(&mut input);
            assert!(
                matches!(
                    parse_read_input(&input).unwrap_err(),
                    ReadPathError::FieldNotAllowed { field: actual, .. } if actual == field
                ),
                "{path} {field}"
            );
        }
    }

    #[test]
    fn artifact_selectors_strip_in_either_order() {
        let base = artifact_path();
        let lines = Some(vec![LineSelection::Inclusive { start: 1, end: 20 }]);
        let cases = [
            (
                format!("{base}:raw"),
                ReadOptions {
                    raw: true,
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:download"),
                ReadOptions {
                    download: true,
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:cursor=Abc_123-x"),
                ReadOptions {
                    cursor: Some("Abc_123-x".into()),
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:1-20"),
                ReadOptions {
                    lines: lines.clone(),
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:raw:1-20"),
                ReadOptions {
                    raw: true,
                    lines: lines.clone(),
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:1-20:raw"),
                ReadOptions {
                    raw: true,
                    lines,
                    ..ReadOptions::default()
                },
            ),
            (
                format!("{base}:1-50,90-100"),
                ReadOptions {
                    lines: Some(vec![
                        LineSelection::Inclusive { start: 1, end: 50 },
                        LineSelection::Inclusive {
                            start: 90,
                            end: 100,
                        },
                    ]),
                    ..ReadOptions::default()
                },
            ),
        ];
        for (path, options) in cases {
            assert_eq!(parse(&path).unwrap(), resource(&base, options), "{path}");
        }
        assert_eq!(
            parse(&base).unwrap(),
            resource(&base, ReadOptions::default())
        );

        let mut question = read_input(&format!("{base}:1-5"));
        question.body.as_mut().unwrap().question = Some("what is this?".into());
        assert_eq!(
            parse_read_input(&question).unwrap(),
            resource(
                &base,
                ReadOptions {
                    question: Some("what is this?".into()),
                    lines: Some(vec![LineSelection::Inclusive { start: 1, end: 5 }]),
                    ..ReadOptions::default()
                }
            )
        );
    }

    #[test]
    fn artifact_leftovers_and_legacy_forms_are_rejected() {
        let base = artifact_path();
        for path in [
            format!("{base}x:raw"),
            format!("{base}:cursor=bad!"),
            format!("{base}:cursor="),
            format!("{base}:cursor=a=b"),
            format!("{base}:question=x"),
            format!("{base}:0"),
            format!("{ARTIFACT_REFERENCE_PREFIX}abc:raw"),
            format!("{base}/extra"),
        ] {
            assert!(
                matches!(
                    parse(&path).unwrap_err(),
                    ReadPathError::InvalidArtifactReference { .. }
                ),
                "{path}"
            );
        }
        let message = parse(&format!("{base}x")).unwrap_err().to_string();
        assert!(message.contains(":download"), "{message}");

        for suffix in ["?question=%20", "?raw=1", "#section", ":1-2?x=y"] {
            assert_eq!(
                parse(&format!("{base}{suffix}")).unwrap_err(),
                ReadPathError::LegacyOptionsSyntax,
                "{suffix}"
            );
        }
        let message = parse(&format!("{base}?question=x"))
            .unwrap_err()
            .to_string();
        assert!(message.contains(":raw"), "{message}");
        assert!(message.contains(":download"), "{message}");
        assert!(message.contains("question field"), "{message}");
    }

    #[test]
    fn http_selectors_respect_the_authority_floor_and_keep_source_text() {
        let source = "https://example.com/a?sig=a%2Bb&x=%3A";
        assert_eq!(
            parse(&format!("{source}:raw")).unwrap(),
            resource(
                source,
                ReadOptions {
                    raw: true,
                    ..ReadOptions::default()
                }
            )
        );
        // 端口属于 authority，没有 path 时整段按 URL 处理。
        assert_eq!(
            parse("https://host:8080").unwrap(),
            resource("https://host:8080", ReadOptions::default())
        );
        assert_eq!(
            parse("https://host:8080/:raw").unwrap(),
            resource(
                "https://host:8080/",
                ReadOptions {
                    raw: true,
                    ..ReadOptions::default()
                }
            )
        );
        assert_eq!(
            parse("https://host:8080:raw").unwrap_err(),
            ReadPathError::InvalidUrl
        );
        // 普通 fragment 保留源语义；末尾选择器仍可剥离。
        assert_eq!(
            parse("https://example.com/a#section").unwrap(),
            resource("https://example.com/a#section", ReadOptions::default())
        );
        assert_eq!(
            parse("https://example.com/a#section:1-5").unwrap(),
            resource(
                "https://example.com/a#section",
                ReadOptions {
                    lines: Some(vec![LineSelection::Inclusive { start: 1, end: 5 }]),
                    ..ReadOptions::default()
                }
            )
        );
        // 不符合语法的 token 停止剥离，剩余部分按字面作为地址。
        assert_eq!(
            parse("https://example.com/a:b:raw").unwrap(),
            resource(
                "https://example.com/a:b",
                ReadOptions {
                    raw: true,
                    ..ReadOptions::default()
                }
            )
        );
        assert_eq!(
            parse("https://example.com/:0").unwrap(),
            resource("https://example.com/:0", ReadOptions::default())
        );
        // `%3A` 是字面值，原样保留。
        assert_eq!(
            parse("https://example.com/a%3A:download").unwrap(),
            resource(
                "https://example.com/a%3A",
                ReadOptions {
                    download: true,
                    ..ReadOptions::default()
                }
            )
        );
        assert_eq!(
            parse("https://example.com/a%3Araw").unwrap(),
            resource("https://example.com/a%3Araw", ReadOptions::default())
        );
        // 大小写不敏感的 scheme 同样适用底线规则。
        assert_eq!(
            parse("HTTPS://host:8080").unwrap(),
            resource("HTTPS://host:8080", ReadOptions::default())
        );
    }

    #[test]
    fn http_rejects_legacy_fragments_and_foreign_forms() {
        for path in [
            "https://example.com#stravia?raw=1",
            "https://example.com/a?x=1#stravia?question=q",
            "https://example.com/a#stravia?lines=1-2:download",
        ] {
            assert_eq!(
                parse(path).unwrap_err(),
                ReadPathError::LegacyOptionsSyntax,
                "{path}"
            );
        }
        let digest = "a".repeat(ARTIFACT_DIGEST_LEN);
        for path in [
            "https://stravia/artifact/abc".to_owned(),
            format!("sa:{digest}"),
            "file:///etc/passwd".to_owned(),
            "ftp://example.com/a".to_owned(),
            "stravia://unknown".to_owned(),
            "stravia://turns".to_owned(),
        ] {
            assert_eq!(
                parse(&path).unwrap_err(),
                ReadPathError::InvalidScheme,
                "{path}"
            );
        }
        assert_eq!(parse("/local/file").unwrap_err(), ReadPathError::InvalidUrl);
        for path in ["", "  ", "\t"] {
            assert_eq!(parse(path).unwrap_err(), ReadPathError::BlankPath);
        }
    }

    #[test]
    fn selector_and_question_combinations_are_enforced() {
        let base = artifact_path();
        let http = "https://example.com/a";
        let conflict = |path: String, question: Option<&str>| {
            let mut input = read_input(&path);
            input.body.as_mut().unwrap().question = question.map(str::to_owned);
            match parse_read_input(&input) {
                Err(ReadPathError::ConflictingOptions { reason }) => reason,
                other => panic!("expected conflict for {path}: {other:?}"),
            }
        };
        assert!(conflict(format!("{base}:raw"), Some("q")).contains("question"));
        for path in [
            format!("{base}:download:raw"),
            format!("{base}:download:1-2"),
            format!("{base}:download:cursor=a"),
        ] {
            assert!(conflict(path, None).starts_with("download"));
        }
        assert!(conflict(format!("{base}:download"), Some("q")).starts_with("download"));
        for path in [
            format!("{base}:cursor=a:raw"),
            format!("{base}:cursor=a:1-2"),
        ] {
            assert!(conflict(path, None).starts_with("cursor"));
        }
        assert!(conflict(format!("{base}:cursor=a"), Some("q")).starts_with("cursor"));
        assert!(conflict(format!("{http}:cursor=a"), None).contains("Artifact"));

        // 行范围与 question 可以共存；raw 与行范围可以共存。
        let mut lines = read_input(&format!("{http}:1-5"));
        lines.body.as_mut().unwrap().question = Some("q".into());
        assert!(parse_read_input(&lines).is_ok());
        assert!(parse(&format!("{http}:raw:1-5")).is_ok());
    }

    #[test]
    fn repeated_selectors_are_rejected() {
        let base = artifact_path();
        assert_eq!(
            parse(&format!("{base}:raw:raw")).unwrap_err(),
            ReadPathError::DuplicateSelector { selector: "raw" }
        );
        assert_eq!(
            parse(&format!("{base}:download:download")).unwrap_err(),
            ReadPathError::DuplicateSelector {
                selector: "download"
            }
        );
        assert_eq!(
            parse(&format!("{base}:cursor=a:cursor=b")).unwrap_err(),
            ReadPathError::DuplicateSelector { selector: "cursor" }
        );
        let error = parse(&format!("{base}:1-2:3-4")).unwrap_err();
        assert!(matches!(error, ReadPathError::InvalidLineSelection { .. }));
        assert!(error
            .to_string()
            .contains("combine line ranges with commas"));
        assert!(matches!(
            parse("https://example.com/a:1-2:3-4").unwrap_err(),
            ReadPathError::InvalidLineSelection { .. }
        ));
    }

    #[test]
    fn line_selections_merge_and_check_bounds() {
        assert_eq!(
            parse_line_selections("5+3,1-2,2-5,-2").unwrap(),
            [
                LineSelection::Inclusive { start: 1, end: 7 },
                LineSelection::Last(2)
            ]
        );
        assert_eq!(
            parse_line_selections("10,3-4,-5,-9").unwrap(),
            [
                LineSelection::Inclusive { start: 3, end: 4 },
                LineSelection::From(10),
                LineSelection::Last(9)
            ]
        );
        for selection in [
            "",
            "0",
            "-0",
            "3-2",
            "1+0",
            "1-2-3",
            "18446744073709551615+2",
            "18446744073709551616",
            "1,,2",
            "+1",
            "1 2",
        ] {
            assert!(
                matches!(
                    parse_line_selections(selection),
                    Err(ReadPathError::InvalidLineSelection { .. })
                ),
                "{selection:?}"
            );
        }
        let at_limit = vec!["1-2"; MAX_LINE_SELECTIONS].join(",");
        assert!(parse_line_selections(&at_limit).is_ok());
        let over_limit = vec!["1-2"; MAX_LINE_SELECTIONS + 1].join(",");
        assert!(matches!(
            parse_line_selections(&over_limit),
            Err(ReadPathError::InvalidLineSelection { .. })
        ));
    }

    #[test]
    fn legacy_syntax_errors_name_the_correct_form() {
        for path in ["search://rust", "query://rust"] {
            let error = parse(path).unwrap_err();
            assert_eq!(error, ReadPathError::LegacySearchScheme);
            let message = error.to_string();
            assert!(message.contains("stravia://search"), "{message}");
            assert!(message.contains("question"), "{message}");
        }
        let message = parse(&format!("{}?wait=1", tool_execution_path()))
            .unwrap_err()
            .to_string();
        assert!(message.contains("wait field"), "{message}");
        let message = parse("https://example.com#stravia?raw=1")
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(":raw") && message.contains("question field"),
            "{message}"
        );
    }

    #[test]
    fn errors_do_not_echo_urls_or_field_values() {
        let secret = "secret";
        let conflicting = with_question("https://example.com/a:raw", secret);
        let mut bad_attachment = with_question(&turn_path(), secret);
        bad_attachment.body.as_mut().unwrap().attachments =
            Some(vec![format!("ftp://user:{secret}@example.com")]);
        let mut bad_domain = with_question(SEARCH_PATH, secret);
        bad_domain.body.as_mut().unwrap().allowed_domains =
            Some(vec![format!("user:{secret}@example.com")]);
        let inputs = [
            read_input(&format!("ftp://user:{secret}@example.com")),
            read_input(&format!("https://user:{secret}@example.com:raw")),
            read_input(&format!("https://user:{secret}@example.com#stravia?raw=1")),
            conflicting,
            bad_attachment,
            bad_domain,
        ];
        for input in inputs {
            let message = parse_read_input(&input).unwrap_err().to_string();
            assert!(
                !message.contains(secret) && !message.contains("user"),
                "{message}"
            );
        }
    }

    #[test]
    fn body_forms_and_safe_decoder_errors() {
        let path = "https://example.com/";
        let targets: Vec<_> = [
            json!({"path": path}),
            json!({"path": path, "body": null}),
            json!({"path": path, "body": {}}),
        ]
        .into_iter()
        .map(|value| parse_read_input(&decode_read_input(value).unwrap()).unwrap())
        .collect();
        assert_eq!(targets[0], targets[1]);
        assert_eq!(targets[1], targets[2]);
        for (value, location) in [
            (
                json!({"path": SEARCH_PATH, "question": "secret"}),
                "body.question",
            ),
            (
                json!({"path": path, "body": "{\"question\":\"secret\"}"}),
                "body",
            ),
            (json!({"path": path, "body": 3}), "body"),
            (
                json!({"path": path, "body": {"question": 2}}),
                "body.question",
            ),
            (
                json!({"path": path, "body": {"attachments": ["secret", 1]}}),
                "body.attachments",
            ),
            (
                json!({"path": path, "body": {"allowed_domains": "secret"}}),
                "body.allowed_domains",
            ),
            (json!({"path": path, "body": {"wait": -1}}), "body.wait"),
            (json!({"path": path, "body": {"wait": 1.5}}), "body.wait"),
            (
                json!({"path": path, "body": {"secret-name": "secret-value"}}),
                "body",
            ),
            (
                json!({"path": path, "secret-name": "secret-value"}),
                "top-level",
            ),
        ] {
            let borrowed_error = decode_read_input_ref(&value).unwrap_err();
            let message = decode_read_input(value).unwrap_err().to_string();
            assert_eq!(borrowed_error.to_string(), message);
            assert!(message.contains(location), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }
        let missing = parse_read_input(&decode_read_input(json!({"path": SEARCH_PATH})).unwrap())
            .unwrap_err()
            .to_string();
        assert!(missing.contains("body.question"));
        let arguments = json!({"path": SEARCH_PATH, "body": {"question": "q"}});
        let borrowed = decode_read_input_ref(&arguments).unwrap();
        let repaired = decode_read_input(arguments).unwrap();
        assert_eq!(borrowed, repaired);
        assert!(parse_read_input(&repaired).is_ok());
        let invalid = decode_read_input(json!({"path": path, "body": {"wait": 1}})).unwrap();
        let error = parse_read_input(&invalid).unwrap_err().to_string();
        assert!(error.contains("body.wait") && error.contains("null"));
        assert!(parse_read_input(
            &decode_read_input(json!({"path": path, "body": {"wait": null}})).unwrap()
        )
        .is_ok());
    }

    #[test]
    fn schemas_use_only_path_and_free_form_body() {
        for schema in [input_schema(), model_input_schema()] {
            let properties = schema["properties"].as_object().unwrap();
            assert_eq!(properties.len(), 2);
            assert_eq!(properties["path"]["type"], json!("string"));
            assert_eq!(properties["body"]["type"], json!(["object", "null"]));
            assert_eq!(properties["body"]["additionalProperties"], json!(true));
            assert!(properties["body"].get("properties").is_none());
            assert_eq!(schema["additionalProperties"], json!(false));
        }
        assert_eq!(input_schema()["required"], json!(["path"]));
        assert_eq!(model_input_schema()["required"], json!(["path", "body"]));
    }

    fn history(
        node: HistoryNode,
        lines: Option<Vec<LineSelection>>,
        cursor: Option<&str>,
        question: Option<&str>,
    ) -> ReadTarget {
        ReadTarget::History(HistoryPath {
            node,
            lines,
            cursor: cursor.map(str::to_owned),
            question: question.map(str::to_owned),
        })
    }

    fn history_error(path: &str) -> String {
        match parse(path).unwrap_err() {
            error @ ReadPathError::InvalidHistoryPath { .. } => error.to_string(),
            other => panic!("{path}: unexpected {other:?}"),
        }
    }

    #[test]
    fn history_root_chain_and_transcript_accept_search_question() {
        let nodes = [
            ("stravia://history/", HistoryNode::Root),
            (
                "stravia://history/root-1/",
                HistoryNode::Chain {
                    root_id: "root-1".into(),
                },
            ),
            (
                "stravia://history/root-1/Child_2",
                HistoryNode::Transcript {
                    root_id: "root-1".into(),
                    interaction_id: "Child_2".into(),
                },
            ),
        ];
        for (path, node) in nodes {
            assert_eq!(
                parse_read_input(&with_question(path, "PG 迁移")).unwrap(),
                ReadTarget::History(HistoryPath {
                    node,
                    lines: None,
                    cursor: None,
                    question: Some("PG 迁移".into()),
                }),
                "{path}"
            );
        }
    }

    #[test]
    fn history_search_rejects_tool_paths_and_conflicting_selectors() {
        let tool = "stravia://history/root/child/tools/1";
        let error = parse_read_input(&with_question(tool, "PG 迁移")).unwrap_err();
        assert!(
            matches!(
                error,
                ReadPathError::FieldNotAllowed {
                    field: "question",
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("tool result"), "{error}");
        assert!(error.to_string().contains("tools/<n>"), "{error}");

        for path in [
            "stravia://history/root/child:1-5",
            "stravia://history/:cursor=Ab_9-",
            "stravia://history/root/:cursor=Ab_9-",
            "stravia://history/root/child:cursor=Ab_9-",
        ] {
            let error = parse_read_input(&with_question(path, "PG 迁移")).unwrap_err();
            assert!(
                matches!(error, ReadPathError::ConflictingOptions { .. }),
                "{path}: {error:?}"
            );
            assert!(error.to_string().contains("question"), "{path}: {error}");
        }
    }

    #[test]
    fn history_question_rejects_oversized_text() {
        assert_eq!(
            parse_read_input(&with_question(
                "stravia://history/",
                &"a".repeat(MAX_SEARCH_TEXT_BYTES + 1),
            ))
            .unwrap_err(),
            ReadPathError::QuestionTooLarge
        );
    }

    #[test]
    fn history_paths_parse_four_node_kinds_with_canonical_addresses() {
        let chain = || HistoryNode::Chain {
            root_id: "root-1".into(),
        };
        let transcript = || HistoryNode::Transcript {
            root_id: "root-1".into(),
            interaction_id: "Child_2".into(),
        };
        let tool = || HistoryNode::Tool {
            root_id: "root-1".into(),
            interaction_id: "Child_2".into(),
            index: 12,
        };
        let cases = [
            (
                "stravia://history/",
                history(HistoryNode::Root, None, None, None),
            ),
            (
                "stravia://history/:cursor=Ab_9-",
                history(HistoryNode::Root, None, Some("Ab_9-"), None),
            ),
            (
                "stravia://history/root-1/",
                history(chain(), None, None, None),
            ),
            (
                "stravia://history/root-1/:cursor=c",
                history(chain(), None, Some("c"), None),
            ),
            (
                "stravia://history/root-1/Child_2",
                history(transcript(), None, None, None),
            ),
            (
                "stravia://history/root-1/Child_2/tools/12:cursor=x",
                history(tool(), None, Some("x"), None),
            ),
            (
                "stravia://history/root-1/Child_2/tools/12:-20",
                history(tool(), Some(vec![LineSelection::Last(20)]), None, None),
            ),
        ];
        for (path, expected) in cases {
            let parsed = parse(path).unwrap();
            assert_eq!(parsed, expected, "{path}");
            let ReadTarget::History(history) = parsed else {
                unreachable!()
            };
            let address = path.split_once(":cursor").map_or(path, |(head, _)| head);
            let address = address.strip_suffix(":-20").unwrap_or(address);
            assert_eq!(history.node.address(), address, "{path}");
        }
        assert_eq!(
            parse("stravia://history/r/i:41-58,1-3").unwrap(),
            history(
                HistoryNode::Transcript {
                    root_id: "r".into(),
                    interaction_id: "i".into(),
                },
                Some(vec![
                    LineSelection::Inclusive { start: 1, end: 3 },
                    LineSelection::Inclusive { start: 41, end: 58 },
                ]),
                None,
                None,
            )
        );
    }

    #[test]
    fn history_slash_mistakes_point_to_the_correct_form() {
        let cases = [
            ("stravia://history", "`stravia://history/`"),
            ("stravia://history:cursor=a", "`stravia://history/`"),
            ("stravia://history/root", "`stravia://history/<root-id>/`"),
            (
                "stravia://history/root/child/",
                "`stravia://history/<root-id>/<interaction-id>`",
            ),
            ("stravia://history/root/child/tools", "/tools/<n>`"),
            ("stravia://history/root/child/tools/", "/tools/<n>`"),
            ("stravia://history/root/child/tools/1/", "/tools/<n>`"),
        ];
        for (path, form) in cases {
            let message = history_error(path);
            assert!(message.contains(form), "{path}: {message}");
        }
    }

    #[test]
    fn malformed_history_segments_and_selectors_are_rejected() {
        let too_long = format!("stravia://history/{}/", "a".repeat(65));
        let longest = format!("stravia://history/{}/", "a".repeat(64));
        assert!(parse(&longest).is_ok());
        for path in [
            "stravia://history//",
            "stravia://history/r%41/",
            "stravia://history/r.1/",
            too_long.as_str(),
            "stravia://history/r//i",
            "stravia://history/r/i/tools/0",
            "stravia://history/r/i/tools/01",
            "stravia://history/r/i/tools/1x",
            "stravia://history/r/i/tools/4294967296",
            "stravia://history/r/i/calls/1",
            "stravia://history/r/i/tools/1/extra",
            "stravia://history/r/i:foo",
            "stravia://history/r/i:cursor=",
            "stravia://history/r/i:foo:1-5",
            "stravia://history/:raw",
            "stravia://history/r/i:raw",
            "stravia://history/r/i:download",
            "stravia://history/r/i/tools/1:raw",
            "stravia://history/:1-5",
            "stravia://history/r/:1-5",
        ] {
            history_error(path);
        }
        let segments = (1..=17)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert!(matches!(
            parse(&format!("stravia://history/r/i:{segments}")).unwrap_err(),
            ReadPathError::InvalidLineSelection { .. }
        ));
        assert!(matches!(
            parse("stravia://history/r/i:1-5:cursor=a").unwrap_err(),
            ReadPathError::ConflictingOptions { .. }
        ));
        assert!(matches!(
            parse("stravia://history/r/i:cursor=a:cursor=b").unwrap_err(),
            ReadPathError::DuplicateSelector { selector: "cursor" }
        ));
    }

    #[test]
    fn history_paths_reject_unrelated_fields() {
        type Setter = fn(&mut ReadInput);
        let setters: [(Setter, &str); 3] = [
            (|input| input.body.as_mut().unwrap().wait = Some(1), "wait"),
            (
                |input| input.body.as_mut().unwrap().allowed_domains = Some(vec!["docs.rs".into()]),
                "allowed_domains",
            ),
            (
                |input| input.body.as_mut().unwrap().attachments = Some(vec![artifact_path()]),
                "attachments",
            ),
        ];
        for path in [
            "stravia://history/",
            "stravia://history/r/",
            "stravia://history/r/i",
            "stravia://history/r/i/tools/1",
        ] {
            for (set, field) in setters {
                let mut input = read_input(path);
                set(&mut input);
                let error = parse_read_input(&input).unwrap_err();
                assert!(
                    matches!(
                        error,
                        ReadPathError::FieldNotAllowed { field: actual, .. } if actual == field
                    ),
                    "{path} {field}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn history_path_detection_covers_every_history_spelling_only() {
        for path in [
            "stravia://history",
            "stravia://history/",
            "stravia://history/r/i:1-5",
            "stravia://history:cursor=a",
        ] {
            assert!(is_history_path(path), "{path}");
        }
        for path in [
            "stravia://historyx/",
            "stravia://search",
            "https://example.com/stravia://history/",
        ] {
            assert!(!is_history_path(path), "{path}");
        }
        assert_eq!(
            parse("stravia://historyx/").unwrap_err(),
            ReadPathError::InvalidScheme
        );
    }

    #[test]
    fn search_source_path_parses_ordinal_selectors_and_question() {
        let turn = turn_path();
        assert_eq!(
            parse(&format!("{turn}/sources/3")).unwrap(),
            ReadTarget::SearchSource(SearchSourcePath {
                turn_path: turn.clone(),
                ordinal: 3,
                options: ReadOptions::default(),
            })
        );
        assert_eq!(
            parse(&format!("{turn}/sources/12:1-50:raw")).unwrap(),
            ReadTarget::SearchSource(SearchSourcePath {
                turn_path: turn.clone(),
                ordinal: 12,
                options: ReadOptions {
                    raw: true,
                    lines: Some(vec![LineSelection::Inclusive { start: 1, end: 50 }]),
                    ..ReadOptions::default()
                },
            })
        );
        assert_eq!(
            parse(&format!("{turn}/sources/1:download")).unwrap(),
            ReadTarget::SearchSource(SearchSourcePath {
                turn_path: turn.clone(),
                ordinal: 1,
                options: ReadOptions {
                    download: true,
                    ..ReadOptions::default()
                },
            })
        );
        assert_eq!(
            parse_read_input(&with_question(&format!("{turn}/sources/2"), "key facts")).unwrap(),
            ReadTarget::SearchSource(SearchSourcePath {
                turn_path: turn.clone(),
                ordinal: 2,
                options: ReadOptions {
                    question: Some("key facts".to_owned()),
                    ..ReadOptions::default()
                },
            })
        );
    }

    #[test]
    fn search_source_path_rejects_invalid_references_and_disallowed_options() {
        let turn = turn_path();
        let short_turn = format!("{TURN_REFERENCE_PREFIX}{}", "a".repeat(TURN_ID_LEN - 1));
        for invalid in [
            format!("{turn}/sources"),
            format!("{turn}/sources/"),
            format!("{turn}/sources/0"),
            format!("{turn}/sources/01"),
            format!("{turn}/sources/abc"),
            format!("{turn}/sources/1/extra"),
            format!("{turn}/sources/1/"),
            format!("{turn}/sources/1?x=1"),
            format!("{turn}/sources/1#frag"),
            format!("{turn}/sources/1:unknown"),
            format!("{turn}/sources:raw"),
            format!("{short_turn}/sources/1"),
            format!("{turn}/sources/999999999999999999999"),
        ] {
            assert_eq!(
                parse(&invalid).unwrap_err(),
                ReadPathError::InvalidSearchSourceReference,
                "{invalid}"
            );
        }
        assert!(matches!(
            parse(&format!("{turn}/sources/1:0-5")).unwrap_err(),
            ReadPathError::InvalidLineSelection { .. }
        ));
        assert!(matches!(
            parse(&format!("{turn}/sources/1:cursor=abc")).unwrap_err(),
            ReadPathError::ConflictingOptions { .. }
        ));
        assert!(matches!(
            parse_read_input(&with_question(&format!("{turn}/sources/1:raw"), "q")).unwrap_err(),
            ReadPathError::ConflictingOptions { .. }
        ));
        for (field, input) in [
            ("attachments", {
                let mut input = read_input(&format!("{turn}/sources/1"));
                input.body.as_mut().unwrap().attachments =
                    Some(vec!["https://example.com/a.png".to_owned()]);
                input
            }),
            ("allowed_domains", {
                let mut input = read_input(&format!("{turn}/sources/1"));
                input.body.as_mut().unwrap().allowed_domains = Some(vec!["example.com".to_owned()]);
                input
            }),
            ("wait", {
                let mut input = read_input(&format!("{turn}/sources/1"));
                input.body.as_mut().unwrap().wait = Some(5);
                input
            }),
        ] {
            let error = parse_read_input(&input).unwrap_err();
            assert!(
                matches!(
                    error,
                    ReadPathError::FieldNotAllowed { field: actual, .. } if actual == field
                ),
                "{field}: {error:?}"
            );
        }
    }
}
