//! 媒体、平台模型和客户端接入的 HTTP 传输契约。
#![allow(dead_code)]
use serde_json::Value;
use std::collections::BTreeMap;
use utoipa::ToSchema;
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum GenerationKind {
    Image,
    Speech,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnderstandingKind {
    Image,
    Audio,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum MediaLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnderstandingMode {
    NativeInference,
    SttBridge,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnderstandingStatus {
    Disabled,
    Unavailable,
    Available,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TaskModelStatus {
    Unset,
    Available,
    Unavailable,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClientImageStatus {
    Available,
    Disabled,
    NoModels,
}
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClientSearchStatus {
    Available,
    Disabled,
    Unbound,
}
#[derive(ToSchema)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ClientTool {
    CodexCli,
    ClaudeCode,
    Opencode,
    Openclaw,
    HermesAgent,
    Trae,
    Workbuddy,
    Zcode,
    DeepseekHarness,
    Pi,
    Omp,
    Antigravity,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MediaData<T> {
    data: T,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationSwitch {
    enabled: bool,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationSettings {
    image: GenerationSwitch,
    speech: GenerationSwitch,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationUpdate {
    revision: u64,
    image: GenerationSwitch,
    speech: GenerationSwitch,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationValidation {
    valid: bool,
    #[schema(required)]
    code: Option<String>,
    #[schema(required)]
    message: Option<String>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationChecks {
    image: GenerationValidation,
    speech: GenerationValidation,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationView {
    revision: u64,
    config: GenerationSettings,
    validation: GenerationChecks,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GenerationRoute {
    id: String,
    #[schema(required)]
    name: Option<String>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UnderstandingModel {
    id: String,
    model_id: String,
    display_name: String,
    supported_thinking_levels: Vec<MediaLevel>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MediaRouteSummary {
    id: String,
    model_id: String,
    display_name: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UnderstandingImage {
    revision: u64,
    enabled: bool,
    #[schema(required)]
    model_id: Option<String>,
    #[schema(required)]
    thinking_level: Option<MediaLevel>,
    state: UnderstandingStatus,
    eligible_models: Vec<UnderstandingModel>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UnderstandingAudio {
    revision: u64,
    enabled: bool,
    #[schema(required)]
    model_id: Option<String>,
    #[schema(required)]
    thinking_level: Option<MediaLevel>,
    state: UnderstandingStatus,
    eligible_models: Vec<UnderstandingModel>,
    mode: UnderstandingMode,
    eligible_stt_routes: Vec<MediaRouteSummary>,
    eligible_text_models: Vec<UnderstandingModel>,
    stt_route_id: Option<String>,
    default_language: Option<String>,
    default_prompt: Option<String>,
    max_audio_duration_sec: Option<u32>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UnderstandingView {
    image: UnderstandingImage,
    audio: UnderstandingAudio,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UnderstandingUpdate {
    revision: u64,
    enabled: bool,
    model_id: Option<String>,
    thinking_level: Option<MediaLevel>,
    mode: Option<UnderstandingMode>,
    stt_route_id: Option<String>,
    default_language: Option<String>,
    default_prompt: Option<String>,
    max_audio_duration_sec: Option<u32>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskModelView {
    revision: u64,
    #[schema(required)]
    route_id: Option<String>,
    status: TaskModelStatus,
    #[schema(required)]
    route: Option<MediaRouteSummary>,
    eligible_routes: Vec<MediaRouteSummary>,
}
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskModelUpdate {
    pub revision: u64,
    #[schema(required)]
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub route_id: Option<String>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TitleInput {
    api_key_id: String,
    user_message: String,
    assistant_message: Option<String>,
    locale: Option<String>,
    thinking_level: Option<MediaLevel>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TitleView {
    #[schema(required)]
    title: Option<String>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupInput {
    vendor_id: String,
    group_id: String,
    #[schema(nullable = false)]
    current_values: Option<BTreeMap<String, Value>>,
    locale: Option<String>,
    thinking_level: Option<MediaLevel>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupView {
    values: BTreeMap<String, Value>,
    #[schema(nullable = false)]
    fallback_applied: Option<bool>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientKey {
    #[schema(write_only)]
    api_key: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientChoice {
    model_id: String,
    display_name: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientOptions {
    models: Vec<ClientChoice>,
    image_generation: ClientImageStatus,
    image_model_count: usize,
    web_search: ClientSearchStatus,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientMapping {
    default_model: String,
    haiku_model: String,
    sonnet_model: String,
    opus_model: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientPreferences {
    web_search: bool,
    #[schema(nullable = false)]
    image_generation: Option<bool>,
    compaction_model: Option<String>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientModelInput {
    model_id: String,
    display_name: String,
    purpose: Option<String>,
    #[schema(nullable = false)]
    supported_thinking_levels: Option<Vec<String>>,
    default_thinking_level: Option<String>,
    #[schema(nullable = false)]
    supports_image_input: Option<bool>,
    #[schema(nullable = false)]
    supports_remote_compaction: Option<bool>,
    context_window: Option<u64>,
    max_output_tokens: Option<u32>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientInput {
    tool: ClientTool,
    host: String,
    #[schema(write_only)]
    api_key: String,
    models: Vec<ClientModelInput>,
    #[schema(nullable = false)]
    transparent_image_input_enabled: Option<bool>,
    mappings: Option<ClientMapping>,
    omp: Option<ClientPreferences>,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientPrompt {
    project_id: String,
    key_id: String,
    input: ClientInput,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientLink {
    url: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientDownload {
    path: String,
    content: String,
}
#[derive(ToSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ClientPlan {
    #[schema(nullable = false)]
    downloads: Option<Vec<ClientDownload>>,
    paths: Vec<String>,
    preview: String,
}
