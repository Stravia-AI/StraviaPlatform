use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};
use sqlx::{FromRow, types::Json};
pub use stravia_vendor_sdk::AccountHoldReason;
use stravia_vendor_sdk::{ConnectionCheckVerification, ValidationIssue};

use crate::pricing::{DisplayCurrency, DisplayMoney};
use crate::thinking::ThinkingLevelMapping;
use crate::thinking::mapping_control;
use stravia_runtime_contract::thinking::ThinkingLevel;

macro_rules! transparent_injections {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        /// An optional platform capability that Transparent Injection can expose for a Key.
        /// Declaration order is the stable canonical order of `TransparentInjectionSet`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum TransparentInjection {
            $($variant),+
        }

        impl TransparentInjection {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }
        }
    };
}

transparent_injections! {
    WebSearch => "web_search",
    MediaUnderstanding => "media_understanding",
    MediaGeneration => "media_generation",
    HistoryRecall => "history_recall",
}

impl TransparentInjection {
    fn allowed_values() -> String {
        Self::ALL
            .iter()
            .map(|item| item.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl FromStr for TransparentInjection {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|item| item.as_str() == s)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown transparent injection {s}; allowed values: {}",
                    Self::allowed_values()
                )
            })
    }
}

/// Selected Transparent Injections for one API Key. Membership is canonicalized on
/// construction; the master switch is deliberately not a member of this set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransparentInjectionSet([bool; TransparentInjection::ALL.len()]);

impl TransparentInjectionSet {
    pub const fn empty() -> Self {
        Self([false; TransparentInjection::ALL.len()])
    }

    pub fn from_items<I: IntoIterator<Item = TransparentInjection>>(items: I) -> Self {
        let mut set = Self::empty();
        for item in items {
            set.0[item as usize] = true;
        }
        set
    }

    pub const fn contains(&self, item: TransparentInjection) -> bool {
        self.0[item as usize]
    }

    pub fn iter(&self) -> impl Iterator<Item = TransparentInjection> + '_ {
        TransparentInjection::ALL
            .iter()
            .copied()
            .filter(|item| self.contains(*item))
    }
}

impl Serialize for TransparentInjectionSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.iter().count()))?;
        for item in self.iter() {
            sequence.serialize_element(item.as_str())?;
        }
        sequence.end()
    }
}

impl<'de> Deserialize<'de> for TransparentInjectionSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InjectionSetVisitor;

        fn invalid_array<E: de::Error>() -> E {
            de::Error::custom(format!(
                "transparent injections must be an array; allowed values: {}",
                TransparentInjection::allowed_values()
            ))
        }

        impl<'de> Visitor<'de> for InjectionSetVisitor {
            type Value = TransparentInjectionSet;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(
                    formatter,
                    "a JSON array of distinct transparent injections (allowed values: {})",
                    TransparentInjection::allowed_values()
                )
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut set = TransparentInjectionSet::empty();
                while let Some(name) = seq.next_element::<String>().map_err(|error| {
                    de::Error::custom(format!(
                        "{error}; allowed values: {}",
                        TransparentInjection::allowed_values()
                    ))
                })? {
                    let item = name
                        .parse::<TransparentInjection>()
                        .map_err(|error| de::Error::custom(error.to_string()))?;
                    if set.contains(item) {
                        return Err(de::Error::custom(format!(
                            "duplicate transparent injection {name}; allowed values: {}",
                            TransparentInjection::allowed_values()
                        )));
                    }
                    set.0[item as usize] = true;
                }
                Ok(set)
            }

            fn visit_map<A: de::MapAccess<'de>>(self, _: A) -> Result<Self::Value, A::Error> {
                Err(invalid_array())
            }
        }

        deserializer.deserialize_any(InjectionSetVisitor)
    }
}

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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum RoutePurpose {
    Inference,
    ImageGeneration,
    WebSearch,
    AudioSpeech,
    AudioTranscription,
}

impl RoutePurpose {
    pub const ALL: [Self; 5] = [
        Self::Inference,
        Self::ImageGeneration,
        Self::WebSearch,
        Self::AudioSpeech,
        Self::AudioTranscription,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::ImageGeneration => "image_generation",
            Self::WebSearch => "web_search",
            Self::AudioSpeech => "audio_speech",
            Self::AudioTranscription => "audio_transcription",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inference" => Some(Self::Inference),
            "image_generation" => Some(Self::ImageGeneration),
            "web_search" => Some(Self::WebSearch),
            "audio_speech" => Some(Self::AudioSpeech),
            "audio_transcription" => Some(Self::AudioTranscription),
            _ => None,
        }
    }

    pub const fn is_audio(self) -> bool {
        matches!(self, Self::AudioSpeech | Self::AudioTranscription)
    }

    pub const fn supports_worker_engine_phase1(self) -> bool {
        self.is_audio()
    }
}

#[derive(Debug, Clone)]
pub struct RouteConfig {
    pub id: super::identity::RouteKey,
    pub model_id: super::identity::RouteId,
    pub display_name: Option<String>,
    /// `None` identifies a historical Route awaiting explicit reconfiguration.
    pub purpose: Option<RoutePurpose>,
    /// Read-only management projection; never persisted with the Route.
    pub image_generation_bound: bool,
    pub speech_generation_bound: bool,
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
    pub context_window: Option<u64>,
    pub supports_image_input: bool,
    /// 只读管理投影：全部配置的 Target 都声明并能选择原生压缩协议，不持久化。
    pub supports_remote_compaction: bool,
    pub targets: Vec<TargetConfig>,
}

impl RouteConfig {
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
    pub image_generation_bound: bool,
    pub speech_generation_bound: bool,
    pub web_search_bound: bool,
    pub default_thinking_level: Option<&'a str>,
    pub billing: Option<&'a crate::pricing::BillingConfig>,
    pub balance: &'a str,
    pub target_provider: &'a str,
    pub target_model: Option<&'a str>,
    pub is_enabled: bool,
    pub created_at: &'a str,
    pub supported_thinking_levels: &'a [ThinkingLevel],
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
            image_generation_bound: route.image_generation_bound,
            speech_generation_bound: route.speech_generation_bound,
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

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiKey {
    pub id: String,
    #[serde(rename = "key")]
    pub token: String,
    pub name: String,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    pub spend_limit_nanos: Option<i64>,
    pub is_enabled: bool,
    #[serde(default)]
    pub mcp_access_enabled: bool,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    #[serde(default)]
    #[sqlx(json)]
    pub transparent_injections: TransparentInjectionSet,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub allow_all_models: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyWithBindings {
    pub id: String,
    #[serde(rename = "key")]
    pub token: String,
    pub name: String,
    pub rpm_limit: Option<i32>,
    /// Display-currency nanos; `None` means unlimited.
    #[serde(skip)]
    pub spend_limit_nanos: Option<i64>,
    /// Raw cumulative spend; HTTP adapters format it into the display currency.
    #[serde(skip)]
    pub spend: crate::storage::traits::ApiKeySpend,
    pub is_enabled: bool,
    #[serde(default)]
    pub mcp_access_enabled: bool,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    #[serde(default)]
    pub transparent_injections: TransparentInjectionSet,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub allow_all_models: bool,
    pub model_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProvider {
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
    None,
}

#[derive(Debug, Clone)]
pub struct CreateProviderRecord {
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
pub struct UpdateProvider {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateApiKey {
    #[serde(default)]
    pub key: Option<String>,
    pub name: String,
    #[serde(default)]
    pub rpm_limit: Option<i32>,
    /// Decimal string in the current display currency; `None` means unlimited.
    #[serde(default)]
    pub spend_limit: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub mcp_access_enabled: bool,
    #[serde(default)]
    pub transparent_injection_enabled: bool,
    #[serde(default)]
    pub transparent_injections: TransparentInjectionSet,
    #[serde(default)]
    pub allow_all_models: Option<bool>,
    #[serde(default)]
    pub model_ids: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateApiKey {
    pub key: Option<String>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub rpm_limit: Option<Option<i32>>,
    /// Decimal string in the current display currency; omitted preserves,
    /// `null` clears, a string replaces.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub spend_limit: Option<Option<String>>,
    pub is_enabled: Option<bool>,
    pub mcp_access_enabled: Option<bool>,
    pub transparent_injection_enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_present")]
    pub transparent_injections: Option<TransparentInjectionSet>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub expires_at: Option<Option<String>>,
    pub allow_all_models: Option<bool>,
    pub model_ids: Option<Vec<String>>,
}

#[cfg(test)]
mod transparent_injection_tests {
    use super::{TransparentInjection, TransparentInjectionSet};

    #[test]
    fn default_injection_set_is_empty() {
        let set = TransparentInjectionSet::default();
        assert_eq!(
            serde_json::to_value(set).expect("empty set JSON"),
            serde_json::json!([])
        );
    }

    #[test]
    fn arbitrary_input_order_serializes_in_canonical_order() {
        let set = serde_json::from_str::<TransparentInjectionSet>(
            r#"["history_recall","media_generation","web_search","media_understanding"]"#,
        )
        .expect("valid injection set");
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            TransparentInjection::ALL.to_vec()
        );
        assert_eq!(
            serde_json::to_value(&set).expect("canonical set JSON"),
            serde_json::json!([
                "web_search",
                "media_understanding",
                "media_generation",
                "history_recall"
            ])
        );
        let round_trip = serde_json::from_str::<TransparentInjectionSet>(
            &serde_json::to_string(&set).expect("set JSON"),
        )
        .expect("round trip");
        assert_eq!(round_trip, set);
    }

    #[test]
    fn unknown_duplicate_and_non_array_values_are_rejected_with_allowed_values() {
        for (case, payload) in [
            ("unknown", r#"["web_search","network_access"]"#),
            ("duplicate", r#"["web_search","web_search"]"#),
            ("non-array", r#"{"web_search":true}"#),
        ] {
            let error = serde_json::from_str::<TransparentInjectionSet>(payload)
                .expect_err(case)
                .to_string();
            assert!(error.contains("allowed values"), "{case}: {error}");
            for name in TransparentInjection::ALL.iter().map(|item| item.as_str()) {
                assert!(error.contains(name), "{case} omitted {name}: {error}");
            }
        }
    }

    #[test]
    fn every_declared_injection_can_be_selected_and_round_tripped() {
        for &item in TransparentInjection::ALL {
            let set = TransparentInjectionSet::from_items([item]);
            assert!(set.contains(item));
            let json = serde_json::to_string(&set).expect("serialize selection");
            let decoded: TransparentInjectionSet =
                serde_json::from_str(&json).expect("parse selection");
            assert_eq!(decoded, set);
        }
    }

    #[test]
    fn members_are_queryable_and_update_omission_preserves_the_set() {
        use super::{CreateApiKey, UpdateApiKey};

        let set = TransparentInjectionSet::from_items([
            TransparentInjection::MediaGeneration,
            TransparentInjection::WebSearch,
        ]);
        assert!(set.contains(TransparentInjection::WebSearch));
        assert!(!set.contains(TransparentInjection::MediaUnderstanding));

        let created: CreateApiKey = serde_json::from_value(serde_json::json!({
            "name": "Injection key",
            "transparent_injections": ["media_generation", "web_search"]
        }))
        .expect("create with injection set");
        assert_eq!(created.transparent_injections, set);

        let omitted: UpdateApiKey =
            serde_json::from_value(serde_json::json!({})).expect("omitted injection update");
        assert_eq!(omitted.transparent_injections, None);
        let null_error = serde_json::from_value::<UpdateApiKey>(serde_json::json!({
            "transparent_injections": null
        }))
        .expect_err("explicit null must not mean omitted")
        .to_string();
        assert!(
            null_error.contains("allowed values"),
            "null error: {null_error}"
        );
        for name in TransparentInjection::ALL.iter().map(|item| item.as_str()) {
            assert!(
                null_error.contains(name),
                "null error omitted {name}: {null_error}"
            );
        }
        let replaced: UpdateApiKey = serde_json::from_value(serde_json::json!({
            "transparent_injections": []
        }))
        .expect("explicit empty injection update");
        assert_eq!(
            replaced.transparent_injections,
            Some(TransparentInjectionSet::empty())
        );
    }
}

#[cfg(test)]
mod api_key_tests {
    use super::{CreateApiKey, UpdateApiKey};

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
/// （`provider` / `api_key` / `worker` scope）。`api_key` 具备完整请求级与上游统计，
/// `provider` / `worker` 仅提供上游尝试级统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StatsFilter {
    #[default]
    All,
    Providers(Vec<String>),
    ApiKeys(Vec<String>),
    Workers(Vec<String>),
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

    /// 解析互斥的 `provider_ids` / `api_key_ids` / `worker_ids` 查询参数（逗号分隔）。
    pub fn from_query_params(
        provider_ids: Option<&str>,
        api_key_ids: Option<&str>,
        worker_ids: Option<&str>,
    ) -> Result<Self, StatsQueryError> {
        match (provider_ids, api_key_ids, worker_ids) {
            (Some(_), Some(_), None) => Err(StatsQueryError(
                "provider_ids and api_key_ids cannot be combined",
            )),
            (Some(_), Some(_), Some(_)) | (Some(_), None, Some(_)) | (None, Some(_), Some(_)) => {
                Err(StatsQueryError(
                    "provider_ids, api_key_ids, and worker_ids cannot be combined",
                ))
            }
            (Some(raw), None, None) => Ok(Self::Providers(Self::parse_ids(raw)?)),
            (None, Some(raw), None) => Ok(Self::ApiKeys(Self::parse_ids(raw)?)),
            (None, None, Some(raw)) => Ok(Self::Workers(Self::parse_ids(raw)?)),
            (None, None, None) => Ok(Self::All),
        }
    }

    /// 空列表、空元素或超过 [`Self::MAX_IDS`] 均为非法查询。
    pub fn validate(&self) -> Result<(), StatsQueryError> {
        match self {
            Self::All => Ok(()),
            Self::Providers(ids) | Self::ApiKeys(ids) | Self::Workers(ids) => {
                Self::validate_ids(ids)
            }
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
pub struct ApiKeyStats {
    pub deleted: bool,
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
