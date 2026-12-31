use anyhow::Context;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, types::Json};
pub use stravia_vendor_sdk::AccountHoldReason;
use stravia_vendor_sdk::{ConnectionCheckVerification, ValidationIssue};

use crate::pricing::{DisplayCurrency, DisplayMoney};
use crate::thinking::ThinkingLevelMapping;
use crate::thinking::mapping_control;
use stravia_runtime_contract::thinking::ThinkingLevel;

pub fn default_provider_auth_mode() -> String {
    "apikey".to_string()
}

pub fn is_valid_provider_auth_mode(value: &str) -> bool {
    matches!(value.trim(), "apikey" | "oauth")
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub vendor: Option<String>,
    pub protocol: String,
    pub base_url: String,
    pub preset_key: Option<String>,
    pub channel: Option<String>,
    pub models_source: Option<String>,
    pub static_models: Option<String>,
    #[serde(skip_serializing)]
    pub api_key: String,
    #[serde(default = "empty_adapter_credentials", skip_serializing)]
    pub adapter_credentials: String,
    /// Non-secret vendor behavior options (JSON object). Unlike
    /// `adapter_credentials` this round-trips to clients so the UI can show
    /// the current state (e.g. the command-code zdr switch). Storage keeps a
    /// JSON string; the API surface is a real object.
    #[serde(default = "empty_vendor_options", with = "vendor_options_json")]
    pub vendor_options: String,
    #[serde(default = "default_provider_auth_mode")]
    pub auth_mode: String,
    #[serde(default = "crate::outbound_proxy::default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(default)]
    #[sqlx(default)]
    pub rpm_limit: Option<i32>,
    /// Latest effective Provider cost basis; read-only runtime projection.
    #[serde(default)]
    #[sqlx(skip)]
    pub cost_basis: crate::pricing::CostBasis,
    pub last_test_success: Option<bool>,
    pub last_test_at: Option<String>,
    pub is_enabled: bool,
    /// ADR-0073 凭据失效：`ok` / `invalid`。上游明确拒绝当前凭据组合后由
    /// 条件写置为 `invalid`，只有新凭据证据（凭据变更、OAuth 重绑或刷新
    /// 成功、连接检查明确验证凭据成功）才恢复 `ok`。与 `is_enabled` 正交。
    #[serde(default = "default_credential_status")]
    pub credential_status: String,
    pub credential_invalid_at: Option<String>,
    /// 行写入代际，用于凭据失效的条件写竞态保护；不进入 API 序列化。
    #[serde(default, skip_serializing)]
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

pub fn default_credential_status() -> String {
    "ok".to_string()
}

/// ADR-0073：发起请求时锁定的凭据代际。标记失效时若代际已变化（管理员
/// 改了凭据、OAuth 已刷新/重绑），说明拒绝证据属于旧凭据，放弃写入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCredentialVersion {
    pub provider_revision: i64,
    /// 请求带 OAuth 凭据时锁定 `provider_oauth_credentials.status_version`；
    /// 无 OAuth 连接时为 `None`，标记时要求该 Provider 仍无 OAuth 行。
    pub oauth_status_version: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowanceSuspension {
    pub suspended_at: String,
    pub triggered_keys: Vec<String>,
    /// UTC Unix milliseconds, matching Allowance Item reset timestamps.
    pub earliest_reset_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowanceSuspensionState {
    pub suspended: bool,
    pub suspended_at: Option<String>,
    pub triggered_keys: Vec<String>,
    /// UTC Unix milliseconds; a removed trigger can invalidate this aggregate.
    pub earliest_reset_at: Option<i64>,
    /// UTC Unix microseconds preserve ordering between rapid completed reads.
    pub evidence_completed_at: i64,
}

impl AllowanceSuspensionState {
    pub fn suspension(&self) -> Option<AllowanceSuspension> {
        if !self.suspended {
            return None;
        }
        Some(AllowanceSuspension {
            suspended_at: self.suspended_at.clone()?,
            triggered_keys: self.triggered_keys.clone(),
            earliest_reset_at: self.earliest_reset_at,
        })
    }
}

/// ADR-0111：上游账号受限或需人工干预的对外投影。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAccountHold {
    pub reason: stravia_vendor_sdk::AccountHoldReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
    pub held_at: String,
    pub updated_at: String,
}

/// ADR-0111：`provider_account_holds` 持久化状态（保留清除水位，防止旧在途请求复活挂起）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAccountHoldState {
    pub held: bool,
    pub reason: Option<stravia_vendor_sdk::AccountHoldReason>,
    pub source_operation: Option<String>,
    pub account_label: Option<String>,
    pub action_url: Option<String>,
    pub learn_more_url: Option<String>,
    pub held_at: Option<String>,
    pub updated_at: String,
    pub evidence_revision: i64,
    pub evidence_oauth_connection_id: Option<String>,
    pub evidence_at_micros: i64,
    pub cleared_at_micros: i64,
}

impl ProviderAccountHoldState {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn clear(&mut self, cleared_at_micros: i64, updated_at: String) {
        self.held = false;
        self.reason = None;
        self.source_operation = None;
        self.account_label = None;
        self.action_url = None;
        self.learn_more_url = None;
        self.held_at = None;
        self.updated_at = updated_at;
        self.cleared_at_micros = self
            .cleared_at_micros
            .max(self.evidence_at_micros)
            .max(cleared_at_micros);
    }

    pub fn hold(&self) -> Option<ProviderAccountHold> {
        if !self.held {
            return None;
        }
        Some(ProviderAccountHold {
            reason: self.reason?,
            source_operation: self.source_operation.clone(),
            account_label: self.account_label.clone(),
            action_url: self.action_url.clone(),
            learn_more_url: self.learn_more_url.clone(),
            held_at: self.held_at.clone()?,
            updated_at: self.updated_at.clone(),
        })
    }
}

/// ADR-0111：记录账号挂起时的代际与证据载体。
/// 绑定 `oauth_connection_id`（而非 `status_version`），因为 OAuth Token 刷新
/// 不会解决账号封禁/验证，但重新授权会更换 `connection_id`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAccountHoldEvidence {
    pub provider_revision: i64,
    pub oauth_connection_id: Option<String>,
    pub started_at_micros: i64,
    pub reason: stravia_vendor_sdk::AccountHoldReason,
    pub source_operation: String,
    pub account_label: Option<String>,
    pub action_url: Option<String>,
    pub learn_more_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow, PartialEq, Eq)]
pub struct OAuthCredential {
    pub provider_id: String,
    pub connection_id: String,
    pub driver_key: String,
    pub scheme: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    pub resource_url: Option<String>,
    pub subject_id: Option<String>,
    pub scopes: String,
    pub meta: String,
    pub status: String,
    pub status_version: i32,
    pub last_error: Option<String>,
    pub last_refresh_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpsertOAuthCredential {
    pub driver_key: String,
    pub scheme: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    pub resource_url: Option<String>,
    pub subject_id: Option<String>,
    pub scopes: Option<String>,
    pub meta: Option<String>,
}

pub use stravia_observation::types::RoutePurpose;

/// 只接受引擎、单一用途和形状均已确认的文本模型；空间身份由节点生成。
pub fn worker_text_model(
    engine_id: &str,
    capabilities: &stravia_worker_contract::ModelCapabilityMetadata,
) -> Option<(RoutePurpose, stravia_worker_contract::TextModelMetadata)> {
    use stravia_worker_contract::{ENGINE_ID_LLAMA_CPP, ModelPurposeKind};

    if engine_id != ENGINE_ID_LLAMA_CPP {
        return None;
    }
    let purpose = match capabilities.supported_purposes.as_slice() {
        [ModelPurposeKind::Embedding] => RoutePurpose::Embedding,
        [ModelPurposeKind::Rerank] => RoutePurpose::Rerank,
        _ => return None,
    };
    Some((purpose, capabilities.text()?))
}

/// 绑定和管理投影使用同一份可选用途，保持节点上报的音频用途顺序。
pub fn worker_model_route_purposes<'a>(
    engine_id: &'a str,
    capabilities: &'a stravia_worker_contract::ModelCapabilityMetadata,
) -> impl Iterator<Item = RoutePurpose> + 'a {
    use stravia_worker_contract::ModelPurposeKind;

    capabilities
        .supported_purposes
        .iter()
        .filter_map(move |kind| match kind {
            ModelPurposeKind::AudioSpeech => Some(RoutePurpose::AudioSpeech),
            ModelPurposeKind::AudioTranscription => Some(RoutePurpose::AudioTranscription),
            ModelPurposeKind::Embedding | ModelPurposeKind::Rerank => {
                worker_text_model(engine_id, capabilities).map(|(purpose, _)| purpose)
            }
            _ => None,
        })
}

#[derive(Debug, Clone)]
pub struct RouteConfig {
    pub id: super::identity::RouteKey,
    pub model_id: super::identity::RouteId,
    pub display_name: Option<String>,
    /// `None` identifies a historical Route awaiting explicit reconfiguration.
    pub purpose: Option<RoutePurpose>,
    /// Read-only management projection; never persisted with the Route.
    pub web_search_bound: bool,
    /// 客户端未表达任何推理意图时应用的 Canonical Thinking Level；
    /// `None` 表示不加控制，由上游模型自行决定。
    pub default_thinking_level: Option<String>,
    /// `None` disables billing for this Route.
    pub billing: Option<crate::pricing::BillingConfig>,
    pub balance: String,
    pub is_enabled: bool,
    pub created_at: String,
    pub supported_thinking_levels: Vec<ThinkingLevel>,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub supports_image_input: bool,
    /// 只读管理投影：全部配置的 Target 都声明并能选择原生压缩协议，不持久化。
    pub supports_remote_compaction: bool,
    pub targets: Vec<TargetConfig>,
}

impl RouteConfig {
    /// 删除指定 Provider 时，只有受影响且不再保有任何启用目标的路由才随之删除。
    /// 停用目标不能自动提升为备用；启用的 Worker 和其他 Provider 均可保留路由。
    pub fn orphaned_by_provider_removal(&self, provider_id: &str) -> bool {
        let mut affected = false;
        for target in &self.targets {
            if target
                .provider_id()
                .is_some_and(|id| id.as_str() == provider_id)
            {
                affected = true;
            } else if target.enabled {
                return false;
            }
        }
        affected
    }

    pub fn primary_target(&self) -> Option<&TargetConfig> {
        fn highest_priority<'a>(
            targets: impl Iterator<Item = &'a TargetConfig>,
        ) -> Option<&'a TargetConfig> {
            targets.fold(None, |highest: Option<&TargetConfig>, target| {
                if highest.is_none_or(|current| target.priority > current.priority) {
                    Some(target)
                } else {
                    highest
                }
            })
        }
        highest_priority(self.targets.iter().filter(|target| target.enabled))
            .or_else(|| highest_priority(self.targets.iter()))
    }

    pub fn effective_display_name(&self) -> &str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&self.model_id)
    }

    pub fn refresh_supported_thinking_levels(&mut self) {
        if self.purpose != Some(RoutePurpose::Inference) {
            self.supported_thinking_levels.clear();
            return;
        }
        self.supported_thinking_levels = ThinkingLevel::ALL
            .into_iter()
            .filter(|level| {
                self.targets
                    .iter()
                    .filter(|target| target.enabled)
                    .any(|target| {
                        mapping_control(&target.thinking_level_map, *level)
                            .is_some_and(|control| !control.is_hidden())
                    })
            })
            .collect();
    }
}

#[derive(Serialize)]
pub struct RouteView<'a> {
    pub id: &'a str,
    pub model_id: &'a str,
    pub display_name: Option<&'a str>,
    pub purpose: Option<RoutePurpose>,
    pub web_search_bound: bool,
    pub default_thinking_level: Option<&'a str>,
    pub billing: Option<&'a crate::pricing::BillingConfig>,
    pub balance: &'a str,
    pub target_provider: &'a str,
    pub target_model: Option<&'a str>,
    pub is_enabled: bool,
    pub created_at: &'a str,
    pub supported_thinking_levels: &'a [ThinkingLevel],
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub supports_image_input: bool,
    pub supports_remote_compaction: bool,
    #[serde(serialize_with = "serialize_target_views")]
    pub targets: &'a [TargetConfig],
}

fn serialize_target_views<S: serde::Serializer>(
    targets: &[TargetConfig],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(targets.iter().map(TargetView::from))
}

impl<'a> From<&'a RouteConfig> for RouteView<'a> {
    fn from(route: &'a RouteConfig) -> Self {
        let primary = route.primary_target();
        Self {
            id: &route.id,
            model_id: &route.model_id,
            display_name: route.display_name.as_deref(),
            purpose: route.purpose,
            web_search_bound: route.web_search_bound,
            default_thinking_level: route.default_thinking_level.as_deref(),
            billing: route.billing.as_ref(),
            balance: &route.balance,
            target_provider: primary
                .and_then(|target| target.provider_id())
                .map_or("", |id| id.as_str()),
            target_model: primary.map(|target| target.model_str()),
            is_enabled: route.is_enabled,
            created_at: &route.created_at,
            supported_thinking_levels: &route.supported_thinking_levels,
            max_output_tokens: route.max_output_tokens,
            context_window: route.context_window,
            supports_image_input: route.supports_image_input,
            supports_remote_compaction: route.supports_remote_compaction,
            targets: &route.targets,
        }
    }
}

impl Serialize for RouteConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RouteView::from(self).serialize(serializer)
    }
}

pub const DEFAULT_TARGET_PRIORITY: i32 = 0;
pub const DEFAULT_FIRST_TOKEN_TIMEOUT_MS: i64 = 120_000;
pub const DEFAULT_TARGET_RETRY_BUDGET: i32 = 5;
pub const DEFAULT_TARGET_COOLDOWN_MS: i64 = 120_000;

/// 同层同模型组内 Target 的配置归属：跟随组共享或单账号独立覆盖。
/// 生效的 4 项配置仍物化在每条 Target 行上，选路热路径不读取此字段。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum TargetConfigMode {
    #[default]
    Shared,
    Custom,
}

impl TargetConfigMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Custom => "custom",
        }
    }
}

const fn default_target_enabled() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct TargetConfig {
    pub id: super::identity::TargetId,
    pub model_id: super::identity::RouteKey,
    pub destination: super::identity::TargetDestination,
    pub enabled: bool,
    pub priority: i32,
    pub first_token_timeout_ms: i64,
    pub target_retry_budget: i32,
    pub target_cooldown_ms: i64,
    pub max_queue_wait_ms: Option<u64>,
    pub config_mode: TargetConfigMode,
    pub created_at: String,
    pub thinking_level_map: Vec<ThinkingLevelMapping>,
    /// 管理面读取时从 Provider Model 快照投影的展示名；不持久化，存储层读出时为 `None`，
    /// 快照缺失或未登记名称时也为 `None`，由展示方回退到上游模型 ID。
    pub model_name: Option<String>,
    /// Read-only management projection; storage loads default to `false`.
    pub purpose_mismatch: bool,
    /// Raw output declarations resolved for this saved Target, independent of availability.
    /// Read-only management projection; storage loads leave this empty.
    pub route_purposes: Vec<RoutePurpose>,
}

impl TargetConfig {
    pub fn provider_id(&self) -> Option<&super::identity::ProviderId> {
        self.destination.provider_id()
    }

    pub fn worker_id(&self) -> Option<&super::identity::WorkerId> {
        self.destination.worker_id()
    }

    pub fn worker_engine_id(&self) -> Option<&super::identity::WorkerEngineId> {
        self.destination.worker_engine_id()
    }

    pub fn model(&self) -> Option<&super::identity::UpstreamModelId> {
        self.destination.model()
    }

    pub fn model_str(&self) -> &str {
        self.destination.model_str()
    }

    pub fn is_worker(&self) -> bool {
        self.destination.is_worker()
    }
}

#[derive(Serialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case")]
pub enum TargetView<'a> {
    Provider {
        id: &'a str,
        model_id: &'a str,
        provider_id: &'a str,
        model: &'a str,
        model_name: Option<&'a str>,
        purpose_mismatch: bool,
        route_purposes: &'a [RoutePurpose],
        enabled: bool,
        priority: i32,
        first_token_timeout_ms: i64,
        target_retry_budget: i32,
        target_cooldown_ms: i64,
        config_mode: TargetConfigMode,
        created_at: &'a str,
        thinking_level_map: &'a [ThinkingLevelMapping],
    },
    Worker {
        id: &'a str,
        model_id: &'a str,
        worker_id: &'a str,
        engine_id: &'a str,
        model: &'a str,
        model_name: Option<&'a str>,
        purpose_mismatch: bool,
        route_purposes: &'a [RoutePurpose],
        enabled: bool,
        priority: i32,
        first_token_timeout_ms: i64,
        target_retry_budget: i32,
        target_cooldown_ms: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_queue_wait_ms: Option<u64>,
        config_mode: TargetConfigMode,
        created_at: &'a str,
        thinking_level_map: &'a [ThinkingLevelMapping],
    },
}

impl<'a> From<&'a TargetConfig> for TargetView<'a> {
    fn from(target: &'a TargetConfig) -> Self {
        match &target.destination {
            super::identity::TargetDestination::Model {
                provider_id,
                model_id,
            } => Self::Provider {
                id: &target.id,
                model_id: &target.model_id,
                provider_id: provider_id.as_str(),
                model: model_id.as_str(),
                model_name: target.model_name.as_deref(),
                purpose_mismatch: target.purpose_mismatch,
                route_purposes: &target.route_purposes,
                enabled: target.enabled,
                priority: target.priority,
                first_token_timeout_ms: target.first_token_timeout_ms,
                target_retry_budget: target.target_retry_budget,
                target_cooldown_ms: target.target_cooldown_ms,
                config_mode: target.config_mode,
                created_at: &target.created_at,
                thinking_level_map: &target.thinking_level_map,
            },
            super::identity::TargetDestination::WorkerEngine {
                worker_id,
                engine_id,
                model_id,
            } => Self::Worker {
                id: &target.id,
                model_id: &target.model_id,
                worker_id: worker_id.as_str(),
                engine_id: engine_id.as_str(),
                model: model_id.as_str(),
                model_name: target.model_name.as_deref(),
                purpose_mismatch: target.purpose_mismatch,
                route_purposes: &target.route_purposes,
                enabled: target.enabled,
                priority: target.priority,
                first_token_timeout_ms: target.first_token_timeout_ms,
                target_retry_budget: target.target_retry_budget,
                target_cooldown_ms: target.target_cooldown_ms,
                max_queue_wait_ms: target.max_queue_wait_ms,
                config_mode: target.config_mode,
                created_at: &target.created_at,
                thinking_level_map: &target.thinking_level_map,
            },
        }
    }
}

impl Serialize for TargetConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        TargetView::from(self).serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum RouteSelectionStrategy {
    /// Selects the Target carrying the least weighted traffic in the last 24 hours.
    #[default]
    TrafficEqualization,
    /// Selects the fastest reliable Target when enough recent samples exist.
    LatencyPreference,
}

impl RouteSelectionStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TrafficEqualization => "traffic_equalization",
            Self::LatencyPreference => "latency_preference",
        }
    }
}

impl std::str::FromStr for RouteSelectionStrategy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "traffic_equalization" => Ok(Self::TrafficEqualization),
            "latency_preference" => Ok(Self::LatencyPreference),
            other => anyhow::bail!("unsupported Route Scheduling Strategy: {other}"),
        }
    }
}

pub const DEFAULT_PROJECT_ID: &str = "default";

/// 内置图标标识或仅含像素的 PNG 缩略图。只在写入边界解码，不在列表读取时重复处理图片。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[sqlx(transparent)]
#[serde(try_from = "String")]
pub struct ProjectIcon(String);

impl Default for ProjectIcon {
    fn default() -> Self {
        Self("orbit".to_owned())
    }
}

impl TryFrom<String> for ProjectIcon {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use image::{ImageFormat, ImageReader, Limits};
        use std::io::Cursor;

        const PREFIX: &str = "data:image/png;base64,";
        const INVALID: &str = "expected a built-in project icon or a PNG thumbnail up to 64 × 64";
        if matches!(
            value.as_str(),
            "orbit" | "folder" | "box" | "code" | "rocket" | "globe" | "layers" | "flask-conical"
        ) {
            return Ok(Self(value));
        }
        if value.len() > 32 * 1024 {
            return Err(INVALID);
        }
        let png = STANDARD
            .decode(value.strip_prefix(PREFIX).ok_or(INVALID)?)
            .map_err(|_| INVALID)?;
        let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
        let mut limits = Limits::default();
        limits.max_image_width = Some(64);
        limits.max_image_height = Some(64);
        limits.max_alloc = Some(1024 * 1024);
        reader.limits(limits);
        let image = reader.decode().map_err(|_| INVALID)?.into_rgba8();
        // 重新编码，避免把文件元数据、动画帧或图片尾部的任意附加内容存入项目。
        let mut clean = Cursor::new(Vec::new());
        image
            .write_to(&mut clean, ImageFormat::Png)
            .map_err(|_| INVALID)?;
        let mut icon = String::from(PREFIX);
        STANDARD.encode_string(clean.into_inner(), &mut icon);
        Ok(Self(icon))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: ProjectIcon,
    pub is_default: bool,
    pub is_enabled: bool,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub spend_limit_nanos: Option<i64>,
    pub allow_all_models: bool,
    #[serde(default)]
    #[sqlx(json)]
    pub feature_overrides_json: serde_json::Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectWithBindings {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: ProjectIcon,
    pub is_default: bool,
    pub is_enabled: bool,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    #[serde(skip)]
    pub spend_limit_nanos: Option<i64>,
    /// Raw cumulative spend; HTTP adapters format it into the display currency.
    #[serde(skip)]
    pub spend: crate::storage::traits::ProjectSpend,
    pub allow_all_models: bool,
    pub model_ids: Vec<String>,
    pub feature_overrides: serde_json::Value,
    pub api_key_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProject {
    pub name: String,
    /// Defaults to orbit when omitted.
    #[serde(default)]
    pub icon: ProjectIcon,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub is_enabled: Option<bool>,
    #[serde(default)]
    pub rpm_limit: Option<i32>,
    /// Decimal string in the current display currency; `None` means unlimited.
    #[serde(default)]
    pub spend_limit: Option<String>,
    /// 有消费上限时可选。首次清零发生在保存之后的下一个周期边界。
    #[serde(default)]
    pub spend_reset_policy: Option<crate::spend_reset::SpendResetPolicy>,
    #[serde(default)]
    pub allow_all_models: Option<bool>,
    #[serde(default)]
    pub model_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateProject {
    pub name: Option<String>,
    /// Omission preserves the current icon; explicit null is invalid.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub icon: Option<ProjectIcon>,
    pub description: Option<String>,
    pub is_enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub rpm_limit: Option<Option<i32>>,
    /// Decimal string in the current display currency; omitted preserves,
    /// `null` clears, a string replaces.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub spend_limit: Option<Option<String>>,
    /// 省略保留，显式 null 关闭；取消上限时一并关闭。调整周期不赠送新额度。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub spend_reset_policy: Option<Option<crate::spend_reset::SpendResetPolicy>>,
    pub allow_all_models: Option<bool>,
    pub model_ids: Option<Vec<String>>,
}

/// 当前用户的消费设置增量。省略保留，显式 null 清除；不能指定其他用户或更改 RPM。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateUserSpend {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub spend_limit: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub spend_reset_policy: Option<Option<crate::spend_reset::SpendResetPolicy>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiKey {
    pub id: String,
    #[serde(rename = "key")]
    pub token: String,
    pub name: String,
    pub project_id: String,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub spend_limit_nanos: Option<i64>,
    pub is_enabled: bool,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    /// Grants read-only access to history recorded under this key's current project.
    #[serde(default)]
    pub history_recall_enabled: bool,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiKeyWithBindings {
    pub id: String,
    /// 稳定管理用户 ID；空值表示项目共享，不改变用于私有数据隔离的 Key ID。
    pub owner_user_id: Option<String>,
    #[serde(rename = "key")]
    pub token: String,
    pub name: String,
    pub project_id: String,
    #[serde(default)]
    pub project_name: String,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    #[serde(skip)]
    pub spend_limit_nanos: Option<i64>,
    /// Raw cumulative spend; HTTP adapters format it into the display currency.
    #[serde(skip)]
    #[sqlx(flatten)]
    pub spend: crate::storage::traits::ApiKeySpend,
    pub is_enabled: bool,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    /// Grants read-only access to history recorded under this key's current project.
    #[serde(default)]
    pub history_recall_enabled: bool,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProvider {
    #[serde(default)]
    pub rpm_limit: Option<i32>,
    #[serde(default)]
    pub name: Option<String>,
    pub source: ProviderSourceInput,
    #[serde(default)]
    pub credential: ProviderCredentialInput,
    #[serde(default)]
    pub vendor_options: serde_json::Map<String, serde_json::Value>,
    #[serde(default = "crate::outbound_proxy::default_proxy_mode")]
    pub proxy_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ProviderSourceInput {
    Catalog {
        provider_id: String,
        channel_id: String,
        fingerprint: String,
        #[serde(default)]
        base_url_override: Option<String>,
    },
    Custom {
        vendor: String,
        channel: String,
        #[serde(default)]
        protocol: Option<String>,
        base_url: String,
        #[serde(default)]
        models_source: Option<String>,
        #[serde(default)]
        static_models: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ProviderCredentialInput {
    ApiKey {
        value: String,
    },
    SetupToken {
        value: String,
    },
    Fields {
        values: BTreeMap<String, serde_json::Value>,
    },
    #[default]
    #[serde(deserialize_with = "deserialize_empty_credential")]
    None,
}

// serde 的内部标签单元变体忽略剩余字段；用空对象校验，保持调用侧的 None 单元值。
fn deserialize_empty_credential<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(deserializer).map(|_| ())
}

#[derive(Debug, Clone)]
pub struct CreateProviderRecord {
    pub rpm_limit: Option<i32>,
    pub name: String,
    pub vendor: Option<String>,
    pub protocol: String,
    pub base_url: String,
    pub preset_key: Option<String>,
    pub channel: Option<String>,
    pub models_source: Option<String>,
    pub static_models: Option<String>,
    pub api_key: String,
    pub adapter_credentials: String,
    pub vendor_options: String,
    pub auth_mode: String,
    pub proxy_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UpdateProvider {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub rpm_limit: Option<Option<i32>>,
    pub name: Option<String>,
    pub vendor: Option<String>,
    pub protocol: Option<String>,
    pub base_url: Option<String>,
    pub preset_key: Option<String>,
    pub channel: Option<String>,
    pub models_source: Option<String>,
    pub static_models: Option<String>,
    pub api_key: Option<String>,
    pub adapter_credentials: Option<BTreeMap<String, serde_json::Value>>,
    /// Validated against the vendor's declared non-secret `config_fields`;
    /// `None` keeps the stored value, while an empty object reapplies defaults.
    #[serde(default)]
    pub vendor_options: Option<serde_json::Map<String, serde_json::Value>>,
    pub auth_mode: Option<String>,
    pub proxy_mode: Option<String>,
    pub is_enabled: Option<bool>,
    /// Internal flag, never serialized: admin updates resolve into a
    /// full-field rewrite, so the store cannot distinguish "the caller
    /// wrote credential fields" from "fields were backfilled with current
    /// values". Set when the original input only carries display/intent
    /// fields, to keep an existing credential-invalid marker.
    #[serde(skip)]
    pub preserve_credential_status: bool,
}

impl UpdateProvider {
    /// 申诉挂起不能用普通配置写入解除。OAuth 只认重新授权产生的新 connection_id。
    pub(crate) fn replaces_account_credentials(&self, current: &Provider) -> anyhow::Result<bool> {
        if current.auth_mode.trim() == "oauth" {
            return Ok(false);
        }
        if self
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty() && key != current.api_key)
        {
            return Ok(true);
        }
        let Some(values) = self
            .adapter_credentials
            .as_ref()
            .filter(|values| !values.is_empty())
        else {
            return Ok(false);
        };
        let stored = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(
            &current.adapter_credentials,
        )?;
        Ok(values.iter().any(|(key, value)| {
            if key == "apiKey" && value.as_str() == Some(current.api_key.as_str()) {
                return false;
            }
            !value.is_null()
                && !value.as_str().is_some_and(|v| v.trim().is_empty())
                && stored.get(key) != Some(value)
        }))
    }

    /// ADR-0073 黑名单清除：除纯展示/意图字段（name、is_enabled、
    /// models_source、static_models）外，任何字段写入都视为凭据证据场景
    /// 变化（换平台、协议、代理都可能使旧的拒绝证据失效），清除失效标记。
    /// `credential_status` 不在本结构体中，管理 API 无法直接写该字段。
    pub fn resets_credential_status(&self) -> bool {
        self.vendor.is_some()
            || self.protocol.is_some()
            || self.base_url.is_some()
            || self.preset_key.is_some()
            || self.channel.is_some()
            || self.api_key.is_some()
            || self.adapter_credentials.is_some()
            || self.vendor_options.is_some()
            || self.auth_mode.is_some()
            || self.proxy_mode.is_some()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRoute {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub purpose: Option<RoutePurpose>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub model_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub display_name: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub balance: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub targets: Option<Vec<CreateTarget>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub is_enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub default_thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub billing: Option<Option<crate::pricing::BillingConfig>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRoute {
    pub purpose: RoutePurpose,
    pub model_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub balance: Option<String>,
    pub targets: Vec<CreateTarget>,
    #[serde(default)]
    pub default_thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub billing: Option<crate::pricing::BillingConfig>,
}

#[derive(Debug, Clone)]
pub struct CreateTarget {
    pub provider_id: String,
    pub worker_id: Option<String>,
    pub worker_engine_id: Option<String>,
    pub model: String,
    pub enabled: bool,
    pub priority: Option<i32>,
    pub first_token_timeout_ms: Option<i64>,
    pub target_retry_budget: Option<i32>,
    pub target_cooldown_ms: Option<i64>,
    pub max_queue_wait_ms: Option<u64>,
    pub config_mode: Option<TargetConfigMode>,
    pub thinking_level_map: Vec<ThinkingLevelMapping>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "backend_kind", rename_all = "snake_case", deny_unknown_fields)]
enum CreateTargetWire {
    Provider {
        provider_id: String,
        model: String,
        #[serde(default = "default_target_enabled")]
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_token_timeout_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_retry_budget: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_cooldown_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config_mode: Option<TargetConfigMode>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thinking_level_map: Vec<ThinkingLevelMapping>,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
        #[serde(default = "default_target_enabled")]
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_token_timeout_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_retry_budget: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_cooldown_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_queue_wait_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config_mode: Option<TargetConfigMode>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thinking_level_map: Vec<ThinkingLevelMapping>,
    },
}

impl Serialize for CreateTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let has_worker_fields = self.worker_id.is_some() || self.worker_engine_id.is_some();
        let wire = if has_worker_fields {
            CreateTargetWire::Worker {
                worker_id: self.worker_id.clone().unwrap_or_default(),
                engine_id: self.worker_engine_id.clone().unwrap_or_default(),
                model: self.model.clone(),
                enabled: self.enabled,
                priority: self.priority,
                first_token_timeout_ms: self.first_token_timeout_ms,
                target_retry_budget: self.target_retry_budget,
                target_cooldown_ms: self.target_cooldown_ms,
                max_queue_wait_ms: self.max_queue_wait_ms,
                config_mode: self.config_mode,
                thinking_level_map: self.thinking_level_map.clone(),
            }
        } else {
            CreateTargetWire::Provider {
                provider_id: self.provider_id.clone(),
                model: self.model.clone(),
                enabled: self.enabled,
                priority: self.priority,
                first_token_timeout_ms: self.first_token_timeout_ms,
                target_retry_budget: self.target_retry_budget,
                target_cooldown_ms: self.target_cooldown_ms,
                config_mode: self.config_mode,
                thinking_level_map: self.thinking_level_map.clone(),
            }
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CreateTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = CreateTargetWire::deserialize(deserializer)?;
        Ok(match wire {
            CreateTargetWire::Provider {
                provider_id,
                model,
                enabled,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
                config_mode,
                thinking_level_map,
            } => Self {
                provider_id,
                worker_id: None,
                worker_engine_id: None,
                model,
                enabled,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
                max_queue_wait_ms: None,
                config_mode,
                thinking_level_map,
            },
            CreateTargetWire::Worker {
                worker_id,
                engine_id,
                model,
                enabled,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
                max_queue_wait_ms,
                config_mode,
                thinking_level_map,
            } => Self {
                provider_id: String::new(),
                worker_id: Some(worker_id),
                worker_engine_id: Some(engine_id),
                model,
                enabled,
                priority,
                first_token_timeout_ms,
                target_retry_budget,
                target_cooldown_ms,
                max_queue_wait_ms,
                config_mode,
                thinking_level_map,
            },
        })
    }
}

impl CreateTarget {
    pub fn provider(provider_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            enabled: true,
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        }
    }

    pub fn worker(
        worker_id: impl Into<String>,
        engine_id: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: String::new(),
            worker_id: Some(worker_id.into()),
            worker_engine_id: Some(engine_id.into()),
            model: model.into(),
            enabled: true,
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        }
    }

    pub fn resolve_destination(&self) -> anyhow::Result<super::identity::TargetDestination> {
        let model = self.model.trim();
        if model.is_empty() {
            anyhow::bail!("backend model cannot be empty");
        }
        let provider_id = self.provider_id.trim();
        let worker_id = self
            .worker_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let worker_engine_id = self
            .worker_engine_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let has_worker_fields = self.worker_id.is_some() || self.worker_engine_id.is_some();

        if !provider_id.is_empty() && has_worker_fields {
            anyhow::bail!(
                "a Target cannot specify both provider_id and worker_id/worker_engine_id"
            );
        }

        if has_worker_fields {
            let worker_id =
                worker_id.ok_or_else(|| anyhow::anyhow!("worker_id cannot be empty"))?;
            let worker_engine_id = worker_engine_id
                .ok_or_else(|| anyhow::anyhow!("worker_engine_id cannot be empty"))?;
            if let Some(wait_ms) = self.max_queue_wait_ms
                && wait_ms > i64::MAX as u64
            {
                anyhow::bail!("max_queue_wait_ms exceeds the supported duration");
            }
            return Ok(super::identity::TargetDestination::worker(
                worker_id.into(),
                worker_engine_id.into(),
                model.into(),
            ));
        }

        if provider_id.is_empty() {
            anyhow::bail!("backend provider_id cannot be empty");
        }
        if self.max_queue_wait_ms.is_some() {
            anyhow::bail!("max_queue_wait_ms is only supported for worker targets");
        }
        Ok(super::identity::TargetDestination::new(
            provider_id.into(),
            model.into(),
        ))
    }

    pub fn from_target_config(target: &TargetConfig) -> Self {
        Self {
            provider_id: target
                .provider_id()
                .map(|id| id.as_str().to_owned())
                .unwrap_or_default(),
            worker_id: target.worker_id().map(|id| id.as_str().to_owned()),
            worker_engine_id: target.worker_engine_id().map(|id| id.as_str().to_owned()),
            model: target.model_str().to_owned(),
            enabled: target.enabled,
            priority: Some(target.priority),
            first_token_timeout_ms: Some(target.first_token_timeout_ms),
            target_retry_budget: Some(target.target_retry_budget),
            target_cooldown_ms: Some(target.target_cooldown_ms),
            max_queue_wait_ms: target.max_queue_wait_ms,
            config_mode: Some(target.config_mode),
            thinking_level_map: target.thinking_level_map.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PutRoute {
    pub purpose: Option<RoutePurpose>,
    pub id: Option<super::identity::RouteKey>,
    pub model_id: super::identity::RouteId,
    pub display_name: Option<String>,
    pub selection_strategy: String,
    pub is_enabled: bool,
    /// `None` leaves existing Target rows untouched, including their IDs and timestamps.
    pub targets: Option<Vec<CreateTarget>>,
    pub default_thinking_level: Option<ThinkingLevel>,
    /// Omitted preserves the existing billing config; `Some(None)` clears it.
    pub billing: Option<Option<crate::pricing::BillingConfig>>,
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

impl PutRoute {
    /// 将完整的路由写入投影为批内草稿，不访问存储。新分配的内部 ID 仅在草稿中有效；
    /// 缺少目标或目标格式错误时返回校验失败。
    pub fn into_draft(self) -> anyhow::Result<RouteConfig> {
        self.materialize(None)
    }

    pub(crate) fn materialize(self, previous: Option<&RouteConfig>) -> anyhow::Result<RouteConfig> {
        let input = self;
        anyhow::ensure!(
            input
                .targets
                .as_ref()
                .is_none_or(|targets| targets.iter().any(|target| target.enabled)),
            "a Route requires at least one enabled Target"
        );
        anyhow::ensure!(
            input.id.is_some() || input.targets.is_some(),
            "a new Route requires Targets"
        );
        let storage_id = input
            .id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_else(|| {
                stravia_runtime_contract::identifier::RouteRecordId::new().into_string()
            });
        let billing = input
            .billing
            .unwrap_or_else(|| previous.and_then(|route| route.billing.clone()));
        if input.targets.is_none() {
            let mut route = previous.context("Route not found for update")?.clone();
            route.model_id = input.model_id;
            route.display_name = input.display_name;
            route.purpose = input.purpose;
            route.balance = input.selection_strategy;
            route.is_enabled = input.is_enabled;
            route.default_thinking_level = input
                .default_thinking_level
                .map(|level| level.as_str().to_owned());
            route.billing = billing;
            route.refresh_supported_thinking_levels();
            return Ok(route);
        }
        let created_at = previous
            .map(|route| route.created_at.clone())
            .unwrap_or_else(now_rfc3339);
        let existing_targets = previous
            .map(|route| route.targets.as_slice())
            .unwrap_or(&[]);
        let targets = input
            .targets
            .expect("checked target replacement")
            .into_iter()
            .map(|target| {
                let destination = target.resolve_destination()?;
                let previous = existing_targets
                    .iter()
                    .find(|current| current.destination == destination);
                Ok(TargetConfig {
                    id: previous
                        .map(|current| current.id.clone())
                        .unwrap_or_else(|| {
                            stravia_runtime_contract::identifier::TargetRecordId::new()
                                .into_string()
                                .into()
                        }),
                    model_id: storage_id.clone().into(),
                    destination,
                    enabled: target.enabled,
                    priority: target.priority.unwrap_or(DEFAULT_TARGET_PRIORITY),
                    first_token_timeout_ms: target
                        .first_token_timeout_ms
                        .unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS),
                    target_retry_budget: target
                        .target_retry_budget
                        .unwrap_or(DEFAULT_TARGET_RETRY_BUDGET),
                    target_cooldown_ms: target
                        .target_cooldown_ms
                        .unwrap_or(DEFAULT_TARGET_COOLDOWN_MS),
                    max_queue_wait_ms: target.max_queue_wait_ms,
                    config_mode: target.config_mode.unwrap_or_default(),
                    created_at: previous
                        .map(|current| current.created_at.clone())
                        .unwrap_or_else(now_rfc3339),
                    thinking_level_map: target.thinking_level_map,
                    model_name: None,
                    purpose_mismatch: false,
                    route_purposes: Vec::new(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut route = RouteConfig {
            id: storage_id.clone().into(),
            model_id: input.model_id,
            display_name: input.display_name,
            purpose: input.purpose,
            web_search_bound: false,
            balance: input.selection_strategy,
            is_enabled: input.is_enabled,
            created_at,
            default_thinking_level: input
                .default_thinking_level
                .map(|level| level.as_str().to_string()),
            billing,
            supported_thinking_levels: Vec::new(),
            max_output_tokens: None,
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets,
        };
        route.refresh_supported_thinking_levels();
        Ok(route)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateApiKey {
    #[serde(default)]
    pub key: Option<String>,
    pub name: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub rpm_limit: Option<i32>,
    /// Decimal string in the current display currency; `None` means unlimited.
    #[serde(default)]
    pub spend_limit: Option<String>,
    /// 有消费上限时可选。首次清零发生在保存之后的下一个周期边界。
    #[serde(default)]
    pub spend_reset_policy: Option<crate::spend_reset::SpendResetPolicy>,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    /// Grants read-only access to history recorded under this key's current project.
    #[serde(default)]
    pub history_recall_enabled: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateApiKey {
    pub key: Option<String>,
    pub name: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub rpm_limit: Option<Option<i32>>,
    /// Decimal string in the current display currency; omitted preserves,
    /// `null` clears, a string replaces.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub spend_limit: Option<Option<String>>,
    /// 省略保留，显式 null 关闭；取消上限时一并关闭。调整周期不赠送新额度。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub spend_reset_policy: Option<Option<crate::spend_reset::SpendResetPolicy>>,
    pub is_enabled: Option<bool>,
    pub transparent_injection_enabled: Option<bool>,
    /// Omission preserves the grant. Changing projects always revokes it, even if set to true.
    pub history_recall_enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub expires_at: Option<Option<String>>,
}

#[cfg(test)]
mod api_key_tests {
    use super::{CreateApiKey, UpdateApiKey};

    #[test]
    fn legacy_policy_fields_are_rejected_on_api_key_requests() {
        let created: CreateApiKey = serde_json::from_value(serde_json::json!({
            "name": "Injection key",
            "transparent_injection_enabled": true
        }))
        .expect("create with transparent_injection_enabled");
        assert!(created.transparent_injection_enabled);

        for field in [
            "transparent_injections",
            "mcp_access_enabled",
            "allow_all_models",
            "model_ids",
        ] {
            let mut create = serde_json::json!({ "name": "legacy" });
            create[field] = serde_json::json!(true);
            assert!(
                serde_json::from_value::<CreateApiKey>(create).is_err(),
                "legacy {field} must be rejected on CreateApiKey"
            );

            let mut update = serde_json::json!({});
            update[field] = serde_json::json!(true);
            assert!(
                serde_json::from_value::<UpdateApiKey>(update).is_err(),
                "legacy {field} must be rejected on UpdateApiKey"
            );
        }
    }

    #[test]
    fn api_key_update_distinguishes_omitted_and_null_rpm_limit() {
        let omitted: UpdateApiKey =
            serde_json::from_value(serde_json::json!({})).expect("omitted RPM limit");
        assert_eq!(omitted.rpm_limit, None);

        let cleared: UpdateApiKey = serde_json::from_value(serde_json::json!({
            "rpm_limit": null
        }))
        .expect("null RPM limit");
        assert_eq!(cleared.rpm_limit, Some(None));

        let set: UpdateApiKey = serde_json::from_value(serde_json::json!({
            "rpm_limit": 2
        }))
        .expect("numeric RPM limit");
        assert_eq!(set.rpm_limit, Some(Some(2)));
    }
    #[test]
    fn api_key_dtos_reject_legacy_quota_fields() {
        for field in ["concurrency_limit", "rpm", "rpd", "tpm", "tpd"] {
            let mut create = serde_json::json!({ "name": "legacy" });
            create[field] = serde_json::json!(1);
            assert!(
                serde_json::from_value::<CreateApiKey>(create).is_err(),
                "CreateApiKey accepted legacy field {field}"
            );

            let mut update = serde_json::json!({});
            update[field] = serde_json::json!(1);
            assert!(
                serde_json::from_value::<UpdateApiKey>(update).is_err(),
                "UpdateApiKey accepted legacy field {field}"
            );
        }
    }
}

pub use stravia_web_access::{WebProviderCapabilities, WebProviderKindDescriptor};

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct WebProvider {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing)]
    pub api_key: Option<String>,
    #[serde(default = "crate::outbound_proxy::default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(skip_serializing)]
    pub config_json: Option<Json<serde_json::Value>>,
    pub last_test_success: Option<bool>,
    pub last_test_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateWebProvider {
    pub name: String,
    pub kind: String,
    pub api_key: Option<String>,
    #[serde(default = "crate::outbound_proxy::default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateWebProvider {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub api_key: Option<Option<String>>,
    pub proxy_mode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub config: Option<Option<serde_json::Value>>,
}

/// 面向管理端与 WebUI 的脱敏 Web Provider 视图。
#[derive(Debug, Clone, Serialize)]
pub struct WebProviderView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub api_key_configured: bool,
    pub proxy_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
    pub capabilities: Option<WebProviderCapabilities>,
    pub registered: bool,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub allow_delete: bool,
    pub last_test_success: Option<bool>,
    pub last_test_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebAccessSettings {
    #[serde(default)]
    pub search_provider_ids: Vec<String>,
    #[serde(default)]
    pub fetch_provider_ids: Vec<String>,
    #[serde(default = "crate::outbound_proxy::default_proxy_mode")]
    pub fetch_proxy_mode: String,
}

impl Default for WebAccessSettings {
    fn default() -> Self {
        Self {
            search_provider_ids: Vec::new(),
            fetch_provider_ids: Vec::new(),
            fetch_proxy_mode: crate::outbound_proxy::default_proxy_mode(),
        }
    }
}

/// Long-term Stats Usage uses UTC quarter-hour buckets and half-open windows.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StatsWindow {
    pub start_at: Option<i64>,
    pub end_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsQueryError(pub &'static str);

impl std::fmt::Display for StatsQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for StatsQueryError {}

impl StatsWindow {
    pub const BASE_BUCKET_MS: i64 = 900_000;

    pub fn validate(self) -> Result<(), StatsQueryError> {
        match (self.start_at, self.end_at) {
            (None, None) => Ok(()),
            (Some(start), Some(end))
                if start > 0
                    && end > start
                    && start % Self::BASE_BUCKET_MS == 0
                    && end % Self::BASE_BUCKET_MS == 0 =>
            {
                Ok(())
            }
            _ => Err(StatsQueryError(
                "start_at and end_at must be paired, positive, ordered quarter-hour boundaries",
            )),
        }
    }
}

/// 用量统计的服务端筛选范围：`All` 读取全局桶；过滤值读取对应的边际桶
/// （`provider` / `api_key` / `worker` / `project` scope）。`api_key` 与 `project`
/// 具备完整请求级与上游统计，`provider` / `worker` 仅提供上游尝试级统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StatsFilter {
    #[default]
    All,
    Providers(Vec<String>),
    ApiKeys(Vec<String>),
    Workers(Vec<String>),
    Projects(Vec<String>),
}

/// 模型分布统计的聚合维度：`Route` 按网关路由模型聚合；`Upstream` 按底层调用模型聚合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatsModelGroupBy {
    #[default]
    Route,
    Upstream,
}

impl StatsModelGroupBy {
    pub fn from_query_param(raw: Option<&str>) -> Result<Self, StatsQueryError> {
        match raw {
            None | Some("route") => Ok(Self::Route),
            Some("upstream") => Ok(Self::Upstream),
            Some(_) => Err(StatsQueryError(
                "group_by must be one of 'route' or 'upstream'",
            )),
        }
    }
}

impl StatsFilter {
    pub const MAX_IDS: usize = 100;

    /// 解析互斥的 `provider_ids` / `api_key_ids` / `worker_ids` / `project_ids` 查询参数（逗号分隔）。
    pub fn from_query_params(
        provider_ids: Option<&str>,
        api_key_ids: Option<&str>,
        worker_ids: Option<&str>,
        project_ids: Option<&str>,
    ) -> Result<Self, StatsQueryError> {
        let active = usize::from(provider_ids.is_some())
            + usize::from(api_key_ids.is_some())
            + usize::from(worker_ids.is_some())
            + usize::from(project_ids.is_some());
        if active > 1 {
            return Err(StatsQueryError(
                "provider_ids, api_key_ids, worker_ids, and project_ids cannot be combined",
            ));
        }
        if let Some(raw) = provider_ids {
            Ok(Self::Providers(Self::parse_ids(raw)?))
        } else if let Some(raw) = api_key_ids {
            Ok(Self::ApiKeys(Self::parse_ids(raw)?))
        } else if let Some(raw) = worker_ids {
            Ok(Self::Workers(Self::parse_ids(raw)?))
        } else if let Some(raw) = project_ids {
            Ok(Self::Projects(Self::parse_ids(raw)?))
        } else {
            Ok(Self::All)
        }
    }

    /// 空列表、空元素或超过 [`Self::MAX_IDS`] 均为非法查询。
    pub fn validate(&self) -> Result<(), StatsQueryError> {
        match self {
            Self::All => Ok(()),
            Self::Providers(ids)
            | Self::ApiKeys(ids)
            | Self::Workers(ids)
            | Self::Projects(ids) => Self::validate_ids(ids),
        }
    }

    fn validate_ids(ids: &[String]) -> Result<(), StatsQueryError> {
        if ids.is_empty() {
            return Err(StatsQueryError("stats filter must select at least one id"));
        }
        if ids.iter().any(String::is_empty) {
            return Err(StatsQueryError("stats filter ids must not be empty"));
        }
        if ids.len() > Self::MAX_IDS {
            return Err(StatsQueryError("stats filter accepts at most 100 ids"));
        }
        Ok(())
    }

    fn parse_ids(raw: &str) -> Result<Vec<String>, StatsQueryError> {
        if raw.is_empty() {
            return Err(StatsQueryError("stats filter must select at least one id"));
        }
        let ids: Vec<String> = raw.split(',').map(str::to_owned).collect();
        Self::validate_ids(&ids)?;
        Ok(ids)
    }
}

/// 统计桶与检查点携带的金额累计列。金额以纳单位保存；
/// 有自定义金额的记录计入 `*_custom_nanos`，否则计入 `*_usd_unconverted_nanos`。
#[derive(Debug, Clone, Copy, Default, FromRow)]
pub struct UsageMoneyTotals {
    pub cost_custom_nanos: i64,
    pub cost_usd_unconverted_nanos: i64,
    pub cost_known_count: i64,
    pub cost_unknown_count: i64,
    pub payg_cost_custom_nanos: i64,
    pub payg_cost_usd_unconverted_nanos: i64,
    pub payg_cost_known_count: i64,
    pub payg_cost_unknown_count: i64,
    pub billing_custom_nanos: i64,
    pub billing_usd_unconverted_nanos: i64,
    pub billing_charged_count: i64,
    pub billing_unknown_count: i64,
}

/// 订阅价值对比：窗口内的摊销订阅费用与同窗口的等价按量成本。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubscriptionValue {
    /// 订阅费用：窗口内按生效段线性摊销，`known_count` / `unknown_count` 为 0；
    /// 摊销溢出时 `unknown_count` 为 1。
    pub cost: DisplayMoney,
    /// 同窗口内按订阅基准完成的尝试的按量成本。
    pub usage_equivalent_cost: DisplayMoney,
    /// 等价按量成本 / 订阅费用，4 位小数；订阅费用为零或任一侧不可表示时为 null。
    pub multiple: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, FromRow)]
pub struct StatsOverview {
    /// 所选窗口内的客户端请求数，包括准入前拒绝；内部轮次和重试不重复计数。
    pub total_requests: i64,
    /// 已完成 attempt 的已知净输入合计：逐次 max(总输入-cache-read,0)，任一未知则跳过，全未知为 None。
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_cache_write_tokens: Option<i64>,
    pub total_reasoning_tokens: Option<i64>,
    pub avg_duration_ms: Option<f64>,
    pub avg_first_token_ms: Option<f64>,
    /// 成功 attempt 的 Σ输出 Token / Σ完整耗时（tok/s），包含首字等待。
    /// 无成功样本、任一输出或耗时未知、或总耗时不为正时为 null。
    pub avg_output_tps: Option<f64>,
    /// 已终结请求：完成或最终失败、非客户端取消，排除未发送上游的请求校验拒绝。
    pub terminal_request_count: i64,
    /// 已终结请求中最终失败的数量；取消、断线与进行中不计入。
    pub failed_request_count: i64,
    /// 已终结请求中因同一 Model Turn 内先失败、后成功而自动恢复的请求数；只计一次。
    pub recovered_request_count: i64,
    /// 恢复覆盖已知的已终结请求数：失败请求天然已知未恢复；
    /// 成功请求只有在尝试明细完整或已有恢复证据时才计入，缺失明细保持未知。
    pub recovery_known_request_count: i64,
    /// 上游请求：已完成尝试 + 上游错误；本地失败与未知来源不计入。
    pub upstream_request_count: i64,
    /// 上游错误：失败且错误来源为上游的 Target 尝试。
    pub upstream_error_count: i64,
    #[serde(default)]
    pub image_count: i64,
    #[serde(default)]
    pub input_characters: i64,
    #[serde(default)]
    pub audio_duration_ms: i64,
    #[serde(default)]
    pub audio_duration_known_count: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 所选范围内的内部计费，独立于供应商成本。
    #[sqlx(skip)]
    #[serde(default)]
    pub billing: DisplayMoney,
    /// 实际成本：按量尝试成本 + 订阅摊销（含已删除 Provider）。
    #[sqlx(skip)]
    pub actual_cost: DisplayMoney,
    /// 订阅价值对比；窗口内没有订阅段重叠时为 null。
    #[sqlx(skip)]
    pub subscription: Option<SubscriptionValue>,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StatsSeries {
    /// Absolute start of this presentation bucket within the selected window.
    pub bucket_start: i64,
    /// Effective presentation grain after whole-window coarsening.
    pub bucket_ms: i64,
    /// 按客户端请求开始时间分桶的请求数，包括准入前拒绝。
    pub request_count: i64,
    /// 本桶内已终结请求数；取消、断线与进行中不计入。
    pub terminal_request_count: i64,
    /// 本桶内已终结请求中最终失败的数量。
    pub failed_request_count: i64,
    /// 本桶内因同一 Model Turn 内先失败、后成功而自动恢复的请求数。
    pub recovered_request_count: i64,
    /// 本桶内恢复覆盖已知的已终结请求数；缺失明细保持未知。
    pub recovery_known_request_count: i64,
    /// 本桶内上游请求数（已完成尝试 + 上游错误）。
    pub upstream_request_count: i64,
    /// 本桶内失败且来源为上游的 Target 尝试数。
    pub upstream_error_count: i64,
    /// 已完成 attempt 的已知净输入合计；逐次扣 cache-read 并截为零，不扣 cache-write。
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_cache_write_tokens: Option<i64>,
    pub total_reasoning_tokens: Option<i64>,
    pub avg_duration_ms: Option<f64>,
    pub avg_first_token_ms: Option<f64>,
    /// 本桶成功 attempt 的加权输出速率（tok/s）；完整性规则与 overview 相同。
    pub avg_output_tps: Option<f64>,
    #[serde(default)]
    pub image_count: i64,
    #[serde(default)]
    pub input_characters: i64,
    #[serde(default)]
    pub audio_duration_ms: i64,
    #[serde(default)]
    pub audio_duration_known_count: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 本桶实际成本：按量尝试成本 + 订阅摊销在该桶内的重叠部分。
    #[sqlx(skip)]
    pub actual_cost: DisplayMoney,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

/// 底层调用模型归并项下的原始供应商变体计数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelStatsVariant {
    pub provider_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub request_count: i64,
}

/// 存储层返回的底层模型原始聚合行，由服务层结合 Provider Catalog 与清单绑定做规范归并。
#[derive(Debug, Clone, FromRow)]
pub struct UpstreamModelBreakdownRow {
    pub provider_id: String,
    pub upstream_model: String,
    pub request_count: i64,
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_cache_write_tokens: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ModelStats {
    pub model_id: Option<String>,
    pub deleted: bool,
    pub model: String,
    pub request_count: i64,
    /// 已完成 attempt 的已知净输入合计；任一操作数未知则跳过，全未知为 None。
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_cache_write_tokens: Option<i64>,
    pub total_reasoning_tokens: Option<i64>,
    pub avg_duration_ms: Option<f64>,
    #[serde(default)]
    pub image_count: i64,
    #[serde(default)]
    pub input_characters: i64,
    #[serde(default)]
    pub audio_duration_ms: i64,
    #[serde(default)]
    pub audio_duration_known_count: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 按量成本：全部尝试（订阅 Provider 为等价按量成本）。
    #[sqlx(skip)]
    pub cost: DisplayMoney,
    #[sqlx(skip)]
    pub billing: DisplayMoney,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
    /// 底层调用模型归并命中的规范模型 ID（仅 `group_by=upstream` 且命中目录时有值）。
    #[sqlx(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_id: Option<String>,
    /// 底层调用模型归并包含的原始变体明细（仅 `group_by=upstream` 时填充）。
    #[sqlx(skip)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelStatsVariant>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProviderStats {
    pub provider_id: Option<String>,
    pub deleted: bool,
    pub provider: String,
    /// 该 Provider 的上游请求数：已完成尝试 + 上游错误；重试会重复计入。
    pub upstream_request_count: i64,
    /// 该 Provider 的上游错误数：失败且来源为上游的尝试。
    pub upstream_error_count: i64,
    pub avg_duration_ms: Option<f64>,
    /// 已完成 attempt 的输出 Token 总速（tok/s）：Σoutput / Σ完整上游耗时。
    /// 不扣首 Token 等待；任一已完成 attempt 未报告输出或耗时，或总耗时为零时为 null。
    pub avg_output_tps: Option<f64>,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 窗口内该 Provider 全部受追踪尝试的成本：按量尝试为实际按量成本，
    /// 订阅尝试为等价按量成本。既无受追踪尝试也无订阅段重叠时为 null。
    #[sqlx(skip)]
    pub cost: Option<DisplayMoney>,
    /// 该 Provider 的订阅价值对比；窗口内没有订阅段重叠时为 null。
    #[sqlx(skip)]
    pub subscription: Option<SubscriptionValue>,
    /// 窗口内分摊到该 Provider 的成本：按量尝试的实际成本加订阅在窗口内的摊销，
    /// 与全局实际成本同一口径。不计算成本且窗口内没有订阅段重叠时为 null。
    #[sqlx(skip)]
    pub allocated_cost: Option<DisplayMoney>,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct WorkerStats {
    pub worker_id: Option<String>,
    pub deleted: bool,
    pub worker_name: String,
    /// 该 Worker 的上游请求数：已完成尝试 + 上游错误；重试会重复计入。
    pub upstream_request_count: i64,
    /// 该 Worker 的上游错误数：失败且来源为上游的尝试。
    pub upstream_error_count: i64,
    pub avg_duration_ms: Option<f64>,
    /// 已完成 inference attempt 的输出 Token 总速（tok/s）；非推理尝试不污染分母。
    pub avg_output_tps: Option<f64>,
    #[serde(default)]
    pub image_count: i64,
    #[serde(default)]
    pub input_characters: i64,
    #[serde(default)]
    pub audio_duration_ms: i64,
    #[serde(default)]
    pub audio_duration_known_count: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 窗口内该 Worker 全部受追踪尝试的成本。既无受追踪尝试也无订阅段重叠时为 null。
    #[sqlx(skip)]
    pub cost: Option<DisplayMoney>,
    /// 该 Worker 的订阅价值对比；窗口内没有订阅段重叠时为 null。
    #[sqlx(skip)]
    pub subscription: Option<SubscriptionValue>,
    /// 窗口内分摊到该 Worker 的成本。
    #[sqlx(skip)]
    pub allocated_cost: Option<DisplayMoney>,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UsageSourceStats {
    pub usage_source: String,
    pub owner_user_id: Option<String>,
    pub request_count: i64,
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    #[sqlx(skip)]
    pub cost: DisplayMoney,
    #[sqlx(skip)]
    pub billing: DisplayMoney,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiKeyStats {
    pub deleted: bool,
    /// 个人密钥的不可变计费归属；共享或历史无归属记录为空，删除密钥不抹掉归属。
    pub owner_user_id: Option<String>,
    pub api_key_id: String,
    pub api_key_name: String,
    pub request_count: i64,
    /// 已完成 attempt 的已知净输入合计；任一操作数未知则跳过，全未知为 None。
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub last_used_at: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 按量成本：全部尝试（订阅 Provider 为等价按量成本）。
    #[sqlx(skip)]
    pub cost: DisplayMoney,
    #[sqlx(skip)]
    pub billing: DisplayMoney,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProjectStats {
    pub deleted: bool,
    pub project_id: String,
    pub project_name: String,
    pub request_count: i64,
    /// 仅 24 小时窗口返回，从 start_at 起按小时排列，与 request_count 同口径。
    #[serde(skip_serializing_if = "Option::is_none")]
    #[sqlx(json(nullable))]
    pub hourly_requests: Option<[i64; 24]>,
    pub terminal_request_count: i64,
    pub failed_request_count: i64,
    pub recovered_request_count: i64,
    pub recovery_known_request_count: i64,
    pub upstream_request_count: i64,
    pub upstream_error_count: i64,
    /// 已完成 attempt 的已知净输入合计；任一操作数未知则跳过，全未知为 None。
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub last_used_at: i64,
    #[sqlx(flatten)]
    #[serde(skip)]
    pub money: UsageMoneyTotals,
    /// 按量成本：全部尝试（订阅 Provider 为等价按量成本）。
    #[sqlx(skip)]
    pub cost: DisplayMoney,
    #[sqlx(skip)]
    pub billing: DisplayMoney,
    #[sqlx(skip)]
    pub currency: DisplayCurrency,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResult {
    pub success: bool,
    pub latency_ms: u64,
    pub model: Option<String>,
    pub error: Option<String>,
}

/// Where a connection check stopped. The stage is deliberately coarser than the
/// host/plugin error kind so the UI can localize one sentence per phase without
/// parsing vendor diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionCheckStage {
    Configuration,
    Transport,
    Upstream,
    Response,
}

/// Result of an explicit connection check. `Passed` only claims the verification
/// scope reported by the plugin; `Failed` never carries raw upstream or plugin
/// diagnostics. `Unsupported` means the configuration was locally valid but the
/// channel cannot probe its upstream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderConnectionCheckResult {
    Passed {
        verified: ConnectionCheckVerification,
        duration_ms: u64,
    },
    Failed {
        stage: ConnectionCheckStage,
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_status: Option<u16>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        issues: Vec<ValidationIssue>,
    },
    Unsupported {
        code: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub provider: String,
    pub model_id: String,
    pub context_window: u64,
    pub max_output_tokens: Option<u32>,
    pub embedding_length: Option<u64>,
    pub input_modalities: Vec<String>,
    pub output_modalities: Vec<String>,
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
}

impl Provider {
    pub fn adapter_credential(&self, key: &str) -> Option<String> {
        let mut values =
            serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&self.adapter_credentials)
                .ok()?;
        let value = values.remove(key)?;
        let value = value.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    /// Parsed `vendor_options` object; malformed JSON yields an empty map
    /// rather than failing the request — options only tweak behavior.
    pub fn vendor_options(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str::<serde_json::Value>(&self.vendor_options)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    pub fn effective_api_key(&self) -> String {
        self.adapter_credential("apiKey")
            .unwrap_or_else(|| self.api_key.trim().to_string())
    }

    /// ADR-0073：上游已确认拒绝当前凭据组合。失效 Provider 的 Target
    /// 在调度快照装配时被排除，直到出现新凭据证据。
    pub fn credential_invalid(&self) -> bool {
        self.credential_status == "invalid"
    }

    pub fn effective_auth_mode(&self) -> String {
        let mode = self.auth_mode.trim();
        if mode.is_empty() {
            default_provider_auth_mode()
        } else {
            mode.to_string()
        }
    }

    pub fn effective_models_source(&self) -> Option<&str> {
        self.models_source
            .as_deref()
            .filter(|v| !v.trim().is_empty())
    }
}

fn empty_adapter_credentials() -> String {
    "{}".to_string()
}

fn empty_vendor_options() -> String {
    "{}".to_string()
}

/// Serializes the stored JSON string as a real object and accepts either an
/// object (canonical) or a JSON-encoded string (lenient) on the way in.
mod vendor_options_json {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::from_str::<Value>(value)
            .unwrap_or_else(|_| Value::Object(Default::default()))
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Object(map) => serde_json::to_string(&Value::Object(map))
                .map_err(|error| D::Error::custom(format!("invalid vendor options: {error}"))),
            Value::String(text) => {
                // Lenient: a pre-existing string payload must still parse.
                serde_json::from_str::<Value>(&text).map_err(|error| {
                    D::Error::custom(format!("invalid vendor options: {error}"))
                })?;
                Ok(text)
            }
            Value::Null => Ok("{}".to_string()),
            other => Err(D::Error::custom(format!(
                "vendor options must be an object, got {}",
                ValueTypeLabel(&other)
            ))),
        }
    }

    struct ValueTypeLabel<'a>(&'a Value);

    impl std::fmt::Display for ValueTypeLabel<'_> {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let label = match self.0 {
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Array(_) => "an array",
                _ => "an unrecognized value",
            };
            formatter.write_str(label)
        }
    }
}

impl CreateProviderRecord {
    pub fn into_provider(self, id: String) -> Provider {
        let now = now_rfc3339();
        Provider {
            id,
            name: self.name,
            vendor: self.vendor,
            protocol: self.protocol,
            base_url: self.base_url,
            preset_key: self.preset_key,
            channel: self.channel,
            models_source: self.models_source,
            static_models: self.static_models,
            api_key: self.api_key,
            adapter_credentials: self.adapter_credentials,
            vendor_options: self.vendor_options,
            auth_mode: self.auth_mode,
            rpm_limit: self.rpm_limit,
            proxy_mode: self.proxy_mode,
            cost_basis: crate::pricing::CostBasis::Usage,
            last_test_success: None,
            last_test_at: None,
            is_enabled: true,
            credential_status: "ok".to_string(),
            credential_invalid_at: None,
            revision: 0,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    pub fn effective_models_source(&self) -> Option<&str> {
        self.models_source
            .as_deref()
            .filter(|v| !v.trim().is_empty())
    }
}

impl UpdateProvider {
    pub fn effective_models_source(&self) -> Option<&str> {
        self.models_source
            .as_deref()
            .filter(|v| !v.trim().is_empty())
    }
}
