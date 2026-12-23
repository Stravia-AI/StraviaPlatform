//! 管理 HTTP 的传输类型。规则定义只写；读取只返回模式和管理元数据。
#![allow(dead_code)]
use serde::{Deserialize, Serialize};
use stravia_credential_protection::{CustomRule, CustomRuleSpec};
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub(super) struct RedactionData<T> {
    pub data: T,
}
#[derive(Serialize, ToSchema)]
pub(super) struct RedactionDeleted {
    pub ok: bool,
}
#[derive(Serialize, ToSchema)]
pub(super) struct RedactionRule {
    id: String,
    name: String,
    description: String,
    enabled: bool,
    mode: RedactionMode,
    created_at: i64,
    updated_at: i64,
}
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum RedactionMode {
    Simple,
    Pattern,
}
impl From<CustomRule> for RedactionRule {
    fn from(rule: CustomRule) -> Self {
        Self {
            id: rule.id,
            name: rule.name,
            description: rule.description,
            enabled: rule.enabled,
            mode: match rule.spec {
                CustomRuleSpec::Simple { .. } => RedactionMode::Simple,
                CustomRuleSpec::Pattern { .. } => RedactionMode::Pattern,
            },
            created_at: rule.created_at,
            updated_at: rule.updated_at,
        }
    }
}
#[derive(ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum RedactionSpec {
    Simple {
        text: String,
    },
    Pattern {
        regex: String,
        #[serde(default)]
        secret_group: usize,
        #[serde(default)]
        keywords: Vec<String>,
        min_entropy: Option<f64>,
    },
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RedactionCreate {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    enabled: bool,
    spec: RedactionSpec,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RedactionUpdate {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Omit to keep the stored definition unchanged.
    #[schema(value_type=Option<RedactionSpec>)]
    pub spec: Option<CustomRuleSpec>,
}
fn enabled() -> bool {
    true
}
#[derive(ToSchema)]
pub(super) struct RedactionMatches {
    matches: Vec<CredentialMatch>,
}
#[derive(ToSchema)]
pub(super) struct CredentialRuleCatalog {
    rules: Vec<CredentialRule>,
    prefilter: String,
    filter: String,
}
#[derive(ToSchema)]
pub(super) struct CredentialRule {
    id: String,
    name: String,
    target: String,
    description: String,
    #[schema(required)]
    regex: Option<String>,
    #[schema(required)]
    path: Option<String>,
    secret_group: usize,
    keywords: Vec<String>,
    filter: String,
    components: Vec<CredentialRuleComponent>,
    skip_report: bool,
    specificity: i64,
    confidence: String,
    /// 是否参与检测与出站替换；目录本身是静态的，由管理端按当前设置填写。
    enabled: bool,
}
#[derive(ToSchema)]
pub(super) struct CredentialRuleComponent {
    id: String,
    within: String,
    optional: bool,
}
#[derive(ToSchema)]
pub(super) struct CredentialMatch {
    rule_id: String,
    start: usize,
    end: usize,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}
#[derive(ToSchema)]
pub(super) struct CredentialTextMatch {
    rule_id: String,
    start: usize,
    end: usize,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
    hit: bool,
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryHit {
    rule_id: String,
    source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    tool_id: Option<String>,
    /// 仅用户消息有意义：`true` 是本次输入，`false` 是客户端重放的历史。
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    latest_input: Option<bool>,
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryItem {
    /// `{event.sequence}.{discovery index}`。
    id: String,
    /// 创建事件的发生时间（毫秒）。
    created_at: i64,
    interaction_id: String,
    #[schema(required)]
    run_id: Option<String>,
    #[schema(required)]
    api_key_name: Option<String>,
    /// 由规则 ID 前缀推导，按字典序去重；`rule_ids` 为空时同样为空。
    rule_sets: Vec<RedactionRuleSet>,
    rule_ids: Vec<String>,
    hits: Vec<CredentialDiscoveryHit>,
    omitted_hits: usize,
    /// 载荷携带非空占位符，才能关联后续复用。
    linkable: bool,
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryPage {
    items: Vec<CredentialDiscoveryItem>,
    #[schema(required)]
    next_cursor: Option<String>,
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryField {
    source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    tool_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    tool_name: Option<String>,
}
#[derive(ToSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum CredentialDiscoveryHitDetail {
    Available {
        field: CredentialDiscoveryField,
        /// 全文，不截断。
        text: String,
        /// `secret`：按映射明文命中；`rule`：退化为按所选规则命中。
        hit_basis: RedactionBasis,
        /// `true`：文本与匹配位置已按遮蔽后的文本重算；`false`：明文与原始偏移。
        masked: bool,
        matches: Vec<CredentialTextMatch>,
    },
    Unavailable {
        field: CredentialDiscoveryField,
        /// `not_retained` 或 `missing`。
        reason: RedactionMissing,
    },
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryReuse {
    interaction_id: String,
    #[schema(required)]
    run_id: Option<String>,
    #[schema(required)]
    api_key_name: Option<String>,
    source_type: String,
    #[schema(required)]
    tool_id: Option<String>,
    #[schema(required)]
    latest_input: Option<bool>,
    last_reused_at: i64,
}
#[derive(ToSchema)]
pub(super) struct CredentialDiscoveryReuses {
    /// 载荷携带非空占位符，才能关联后续复用。
    linkable: bool,
    items: Vec<CredentialDiscoveryReuse>,
    /// 当前调用者可见的复用位置总数，与游标和分页大小无关。
    total: i64,
    #[schema(required)]
    next_cursor: Option<String>,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
enum RedactionRuleSet {
    Builtin,
    Custom,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum RedactionBasis {
    Secret,
    Rule,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum RedactionMissing {
    Restricted,
    Missing,
    NotRetained,
}
