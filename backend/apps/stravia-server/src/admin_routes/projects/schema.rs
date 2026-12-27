//! HTTP 投影独立于数据库模型：金额是显示货币的十进制字符串。
use serde::Serialize;
use stravia_api_contract::OffsetPage;
use utoipa::ToSchema;

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResetSchedule {
    Monthly {
        #[schema(minimum = 1, maximum = 31)]
        day: u8,
        time: String,
        timezone: String,
    },
    IntervalDays {
        #[schema(minimum = 1, maximum = 36500)]
        days: u32,
        first_reset_date: String,
        time: String,
        timezone: String,
    },
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Spend {
    spent: String,
    #[schema(required)]
    reset_at: Option<String>,
    #[schema(required)]
    next_reset_at: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectView {
    id: String,
    icon: String,
    name: String,
    description: String,
    is_default: bool,
    is_enabled: bool,
    #[schema(required)]
    rpm_limit: Option<i32>,
    #[schema(required)]
    spend_limit: Option<String>,
    #[schema(required)]
    spend_available: Option<String>,
    #[schema(required)]
    spend_reset_policy: Option<ResetSchedule>,
    spend: Spend,
    allow_all_models: bool,
    model_ids: Vec<String>,
    feature_overrides: std::collections::BTreeMap<String, serde_json::Value>,
    api_key_count: i64,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    name: String,
    #[schema(nullable = false)]
    icon: Option<String>,
    #[schema(nullable = false)]
    description: Option<String>,
    is_enabled: Option<bool>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    allow_all_models: Option<bool>,
    #[schema(nullable = false)]
    model_ids: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectPatch {
    name: Option<String>,
    #[schema(nullable = false)]
    icon: Option<String>,
    description: Option<String>,
    is_enabled: Option<bool>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    allow_all_models: Option<bool>,
    model_ids: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectResult {
    data: ProjectView,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectsResult {
    data: OffsetPage<ProjectView>,
}
#[derive(Serialize, ToSchema)]
pub struct SpendResult {
    data: Spend,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectDeleted {
    pub(super) ok: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectModels {
    data: Vec<ProjectModelView>,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectModelView {
    id: String,
    model_id: String,
    display_name: Option<String>,
    purpose: String,
    is_enabled: bool,
    billing: Option<serde_json::Value>,
    modalities: Option<serde_json::Value>,
    context_window: Option<u64>,
    max_output_tokens: Option<u32>,
    supports_image_input: bool,
    supports_remote_compaction: bool,
    default_thinking_level: Option<String>,
    supported_thinking_levels: Vec<String>,
}
#[derive(Serialize, ToSchema)]
pub struct CapabilityResult {
    data: ProjectCapabilities,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectCapabilities {
    project_id: String,
    web_fetch: CapabilityState,
    web_search: CapabilityState,
    media_understanding: UnderstandingStates,
    media_generation: GenerationStates,
    reversible_redaction: CapabilityState,
}
#[derive(Serialize, ToSchema)]
pub struct UnderstandingStates {
    image: CapabilityState,
    audio: CapabilityState,
}
#[derive(Serialize, ToSchema)]
pub struct GenerationStates {
    image: CapabilityState,
    speech: CapabilityState,
}
#[derive(Serialize, ToSchema)]
pub struct CapabilityState {
    mode: String,
    r#override: serde_json::Value,
    effective: serde_json::Value,
    global_enabled: Option<bool>,
    validation: Option<serde_json::Value>,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CapabilityOverride<T> {
    Inherit,
    Override { config: T },
}
#[derive(Serialize, ToSchema)]
pub struct CapabilitySwitch {
    enabled: bool,
}
#[derive(Serialize, ToSchema)]
pub struct SearchSettings {
    enabled: bool,
    backend: Option<SearchBackend>,
}
#[derive(Serialize, ToSchema)]
pub struct SearchBackend {
    kind: String,
    route_id: Option<String>,
}
#[derive(Serialize, ToSchema)]
pub struct ImageSettings {
    enabled: bool,
    model_id: Option<String>,
    thinking_level: Option<String>,
}
#[derive(Serialize, ToSchema)]
pub struct AudioSettings {
    enabled: bool,
    model_id: Option<String>,
    thinking_level: Option<String>,
    #[serde(default)]
    mode: String,
    stt_route_id: Option<String>,
    default_language: Option<String>,
    default_prompt: Option<String>,
    max_audio_duration_sec: Option<u32>,
}
#[derive(Serialize, ToSchema)]
pub struct RedactionSettings {
    enabled: bool,
    #[serde(default)]
    disabled_builtin_rules: Vec<String>,
    #[serde(default)]
    global_custom_rule_overrides: std::collections::BTreeMap<String, bool>,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RuleSpec {
    Simple {
        text: String,
    },
    Pattern {
        regex: String,
        #[serde(default)]
        secret_group: usize,
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        min_entropy: Option<f64>,
    },
}
#[derive(Serialize, ToSchema)]
pub struct RuleInput {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    enabled: bool,
    spec: RuleSpec,
}
// 存储读出的规则已补齐默认值；输入允许省略，响应明确交付完整字段。
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RuleSpecView {
    Simple {
        text: String,
    },
    Pattern {
        regex: String,
        secret_group: usize,
        keywords: Vec<String>,
        #[schema(required)]
        min_entropy: Option<f64>,
    },
}
#[derive(Serialize, ToSchema)]
pub struct ProjectRule {
    id: String,
    project_id: Option<String>,
    name: String,
    description: String,
    enabled: bool,
    spec: RuleSpecView,
    created_at: i64,
    updated_at: i64,
}
#[derive(Serialize, ToSchema)]
pub struct RuleResult {
    data: ProjectRule,
}
#[derive(Serialize, ToSchema)]
pub struct RulesResult {
    data: Vec<ProjectRule>,
}
#[derive(Serialize, ToSchema)]
pub struct RuleTest {
    text: String,
}
#[derive(Serialize, ToSchema)]
pub struct RuleTestResult {
    data: RuleMatches,
}
#[derive(Serialize, ToSchema)]
pub struct RuleMatches {
    matches: Vec<RuleMatch>,
}
#[derive(Serialize, ToSchema)]
pub struct RuleMatch {
    rule_id: String,
    start: usize,
    end: usize,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}
