use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use stravia_protocol_contract::protocol::ir::{AiRequest, AiResponse, NativeCompactionResponse};

use crate::bindings::stravia::vendor::types;
use crate::descriptor::{Capability, VendorDescriptor};
use crate::envelope::{CANONICAL_FORMAT_VERSION, decode_payload, error};
use crate::host_api::GuestHost;

pub use crate::bindings::stravia::vendor::types::{
    ErrorKind, ModelErrorKind, PluginError, UpstreamFailure,
};

const ACCOUNT_HOLD_SIGNAL_PREFIX: &str = "account_hold:v1:";
const VENDOR_INVALID_REQUEST_TAG: &str = "vendor_invalid_request";
const MAX_ACCOUNT_HOLD_SIGNAL_LEN: usize = 10 * 1024;
const MAX_ACCOUNT_HOLD_URL_LEN: usize = 4096;

/// Canonical reason why an upstream account requires manual intervention before
/// routing can resume (ADR-0111).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountHoldReason {
    VerificationRequired,
    AppealRequired,
    AccountSuspended,
}

impl AccountHoldReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerificationRequired => "verification_required",
            Self::AppealRequired => "appeal_required",
            Self::AccountSuspended => "account_suspended",
        }
    }

    pub fn model_error_kind_tag(self) -> &'static str {
        match self {
            Self::VerificationRequired => "account_verification_required",
            Self::AppealRequired => "account_appeal_required",
            Self::AccountSuspended => "account_suspended",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "verification_required" | "account_verification_required" => {
                Some(Self::VerificationRequired)
            }
            "appeal_required" | "account_appeal_required" => Some(Self::AppealRequired),
            "account_suspended" => Some(Self::AccountSuspended),
            _ => None,
        }
    }
}

/// Structured account-hold signal carried across the WIT boundary via
/// `model-error-kind::other(string)` without changing the WIT ABI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHoldSignal {
    pub reason: AccountHoldReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
}

impl AccountHoldSignal {
    pub fn new(reason: AccountHoldReason) -> Self {
        Self {
            reason,
            action_url: None,
            learn_more_url: None,
        }
    }

    pub fn with_urls(
        reason: AccountHoldReason,
        action_url: Option<String>,
        learn_more_url: Option<String>,
    ) -> Self {
        Self {
            reason,
            action_url: action_url.and_then(|url| sanitize_account_hold_url(&url)),
            learn_more_url: learn_more_url.and_then(|url| sanitize_account_hold_url(&url)),
        }
    }

    pub fn to_model_error_kind(&self) -> ModelErrorKind {
        let sanitized = Self::with_urls(
            self.reason,
            self.action_url.clone(),
            self.learn_more_url.clone(),
        );
        if sanitized.action_url.is_none() && sanitized.learn_more_url.is_none() {
            return ModelErrorKind::Other(sanitized.reason.model_error_kind_tag().to_owned());
        }
        if let Ok(json) = serde_json::to_string(&sanitized) {
            let encoded = format!("{ACCOUNT_HOLD_SIGNAL_PREFIX}{json}");
            if encoded.len() <= MAX_ACCOUNT_HOLD_SIGNAL_LEN {
                return ModelErrorKind::Other(encoded);
            }
        }
        ModelErrorKind::Other(sanitized.reason.model_error_kind_tag().to_owned())
    }

    pub fn from_model_error_kind(kind: &ModelErrorKind) -> Option<Self> {
        let ModelErrorKind::Other(raw) = kind else {
            return None;
        };
        if let Some(reason) = AccountHoldReason::parse(raw) {
            return Some(Self::new(reason));
        }
        let json = raw.strip_prefix(ACCOUNT_HOLD_SIGNAL_PREFIX)?;
        if raw.len() > MAX_ACCOUNT_HOLD_SIGNAL_LEN {
            return None;
        }
        let parsed = serde_json::from_str::<Self>(json).ok()?;
        Some(Self::with_urls(
            parsed.reason,
            parsed.action_url,
            parsed.learn_more_url,
        ))
    }
}

pub fn sanitize_account_hold_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ACCOUNT_HOLD_URL_LEN
        || trimmed
            .bytes()
            .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'<' || byte == b'>')
    {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Recognized transport-specific failures. Unknown wire values are not evidence
/// that replaying a request on another transport is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportFailure {
    Websocket,
}

impl TransportFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Websocket => "websocket",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "websocket" => Some(Self::Websocket),
            _ => None,
        }
    }
}

impl ErrorKind {
    /// Construct an upstream failure while preserving optional canonical model
    /// semantics and Retry-After. The host, not the guest, decides whether and
    /// when to retry.
    pub fn upstream(
        model_error_kind: Option<stravia_protocol_contract::protocol::ir::AiErrorKind>,
        retry_after: Option<Duration>,
    ) -> Self {
        Self::Upstream(UpstreamFailure {
            model_error_kind: model_error_kind.map(Into::into),
            retry_after_milliseconds: retry_after
                .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
            transport_failure: None,
        })
    }

    /// Construct an upstream failure known to be specific to one transport.
    /// This is policy input for the host; guests must not replay the request.
    pub fn upstream_transport(
        model_error_kind: Option<stravia_protocol_contract::protocol::ir::AiErrorKind>,
        retry_after: Option<Duration>,
        transport_failure: TransportFailure,
    ) -> Self {
        let Self::Upstream(mut failure) = Self::upstream(model_error_kind, retry_after) else {
            unreachable!("upstream constructor always returns the upstream variant")
        };
        failure.transport_failure = Some(transport_failure.as_str().to_owned());
        Self::Upstream(failure)
    }

    /// Upstream failure without a known canonical model classification.
    pub fn upstream_unknown() -> Self {
        Self::upstream(None, None)
    }

    /// Upstream failure indicating the provider account requires manual
    /// verification, appeal, or suspension resolution (ADR-0111).
    pub fn upstream_account_hold(signal: AccountHoldSignal) -> Self {
        Self::Upstream(UpstreamFailure {
            model_error_kind: Some(signal.to_model_error_kind()),
            retry_after_milliseconds: None,
            transport_failure: None,
        })
    }

    /// Upstream failure indicating the vendor rejected this request as invalid
    /// for the vendor family as a whole (not an account/target health failure).
    /// Carried across the WIT boundary via `model-error-kind::other(string)`.
    pub fn upstream_vendor_invalid_request() -> Self {
        Self::Upstream(UpstreamFailure {
            model_error_kind: Some(ModelErrorKind::Other(VENDOR_INVALID_REQUEST_TAG.to_owned())),
            retry_after_milliseconds: None,
            transport_failure: None,
        })
    }

    pub fn is_protocol_violation(&self) -> bool {
        matches!(self, Self::Upstream(failure) if matches!(
            &failure.model_error_kind,
            Some(ModelErrorKind::Other(tag)) if tag == crate::codec::CodecError::PROTOCOL_VIOLATION
        ))
    }

    pub fn is_vendor_invalid_request(&self) -> bool {
        matches!(
            self,
            Self::Upstream(failure)
                if matches!(
                    failure.model_error_kind.as_ref(),
                    Some(ModelErrorKind::Other(tag)) if tag == VENDOR_INVALID_REQUEST_TAG
                )
        )
    }

    pub fn account_hold_signal(&self) -> Option<AccountHoldSignal> {
        match self {
            Self::Upstream(failure) => failure
                .model_error_kind
                .as_ref()
                .and_then(AccountHoldSignal::from_model_error_kind),
            _ => None,
        }
    }

    pub fn model_error_kind(&self) -> Option<stravia_protocol_contract::protocol::ir::AiErrorKind> {
        match self {
            Self::Upstream(failure) => failure.model_error_kind.as_ref().map(|kind| {
                if matches!(kind, ModelErrorKind::Other(tag) if tag == VENDOR_INVALID_REQUEST_TAG) {
                    stravia_protocol_contract::protocol::ir::AiErrorKind::InvalidRequest
                } else {
                    kind.into()
                }
            }),
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Upstream(failure) => failure.retry_after_milliseconds.map(Duration::from_millis),
            _ => None,
        }
    }

    pub fn transport_failure(&self) -> Option<TransportFailure> {
        match self {
            Self::Upstream(failure) => failure
                .transport_failure
                .as_deref()
                .and_then(TransportFailure::parse),
            _ => None,
        }
    }

    pub fn is_upstream_failure(&self) -> bool {
        matches!(self, Self::Upstream(_))
    }
}

impl From<stravia_protocol_contract::protocol::ir::AiErrorKind> for ModelErrorKind {
    fn from(value: stravia_protocol_contract::protocol::ir::AiErrorKind) -> Self {
        use stravia_protocol_contract::protocol::ir::AiErrorKind;
        match value {
            AiErrorKind::AuthenticationError => Self::AuthenticationError,
            AiErrorKind::AuthorizationError => Self::AuthorizationError,
            AiErrorKind::NotFoundError => Self::NotFoundError,
            AiErrorKind::RateLimitError => Self::RateLimitError,
            AiErrorKind::QuotaExceeded => Self::QuotaExceeded,
            AiErrorKind::InvalidRequest => Self::InvalidRequest,
            AiErrorKind::ServerError => Self::ServerError,
            AiErrorKind::ServiceUnavailable => Self::ServiceUnavailable,
            AiErrorKind::Timeout => Self::Timeout,
            AiErrorKind::ContentFiltered => Self::ContentFiltered,
            AiErrorKind::ContextLengthExceeded => Self::ContextLengthExceeded,
            AiErrorKind::ModelNotAvailable => Self::ModelNotAvailable,
            AiErrorKind::StreamMidError => Self::StreamMidError,
            AiErrorKind::UnexpectedEof => Self::UnexpectedEof,
            AiErrorKind::Unknown => Self::Unknown,
        }
    }
}

impl From<ModelErrorKind> for stravia_protocol_contract::protocol::ir::AiErrorKind {
    fn from(value: ModelErrorKind) -> Self {
        Self::from(&value)
    }
}

impl From<&ModelErrorKind> for stravia_protocol_contract::protocol::ir::AiErrorKind {
    fn from(value: &ModelErrorKind) -> Self {
        match value {
            ModelErrorKind::AuthenticationError => Self::AuthenticationError,
            ModelErrorKind::AuthorizationError => Self::AuthorizationError,
            ModelErrorKind::NotFoundError => Self::NotFoundError,
            ModelErrorKind::RateLimitError => Self::RateLimitError,
            ModelErrorKind::QuotaExceeded => Self::QuotaExceeded,
            ModelErrorKind::InvalidRequest => Self::InvalidRequest,
            ModelErrorKind::ServerError => Self::ServerError,
            ModelErrorKind::ServiceUnavailable => Self::ServiceUnavailable,
            ModelErrorKind::Timeout => Self::Timeout,
            ModelErrorKind::ContentFiltered => Self::ContentFiltered,
            ModelErrorKind::ContextLengthExceeded => Self::ContextLengthExceeded,
            ModelErrorKind::ModelNotAvailable => Self::ModelNotAvailable,
            ModelErrorKind::StreamMidError => Self::StreamMidError,
            ModelErrorKind::UnexpectedEof => Self::UnexpectedEof,
            ModelErrorKind::Unknown | ModelErrorKind::Other(_) => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod error_conversion_tests {
    use super::*;
    use stravia_protocol_contract::protocol::ir::AiErrorKind;

    #[test]
    fn model_classifications_convert_conservatively() {
        let kind = ModelErrorKind::from(AiErrorKind::RateLimitError);
        assert_eq!(AiErrorKind::from(kind), AiErrorKind::RateLimitError);
        let kind = ModelErrorKind::Other("future-kind".into());
        assert_eq!(AiErrorKind::from(&kind), AiErrorKind::Unknown);
        assert!(matches!(&kind, ModelErrorKind::Other(name) if name == "future-kind"));
    }

    #[test]
    fn account_hold_signal_round_trips_bare_and_with_validated_urls() {
        let bare = AccountHoldSignal::new(AccountHoldReason::AccountSuspended);
        let kind = ErrorKind::upstream_account_hold(bare.clone());
        assert_eq!(kind.account_hold_signal(), Some(bare));
        assert!(matches!(
            &kind,
            ErrorKind::Upstream(UpstreamFailure {
                model_error_kind: Some(ModelErrorKind::Other(tag)),
                ..
            }) if tag == "account_suspended"
        ));

        let with_urls = AccountHoldSignal::with_urls(
            AccountHoldReason::VerificationRequired,
            Some("https://accounts.google.com/signin/continue?plt=abc".into()),
            Some("https://user:pass@evil.example/phish".into()),
        );
        assert_eq!(with_urls.learn_more_url, None);
        let round_trip = ErrorKind::upstream_account_hold(with_urls.clone()).account_hold_signal();
        assert_eq!(round_trip, Some(with_urls));

        let invalid_scheme = AccountHoldSignal::with_urls(
            AccountHoldReason::AppealRequired,
            Some("javascript:alert(1)".into()),
            Some("https://support.google.com/accounts/answer/1".into()),
        );
        assert_eq!(invalid_scheme.action_url, None);
        assert_eq!(
            invalid_scheme.learn_more_url.as_deref(),
            Some("https://support.google.com/accounts/answer/1")
        );
    }

    #[test]
    fn transport_hints_are_open_but_only_websocket_is_recognized() {
        let known = ErrorKind::upstream_transport(
            Some(AiErrorKind::Timeout),
            Some(Duration::from_millis(42)),
            TransportFailure::Websocket,
        );
        assert_eq!(known.transport_failure(), Some(TransportFailure::Websocket));
        assert_eq!(known.model_error_kind(), Some(AiErrorKind::Timeout));
        assert_eq!(known.retry_after(), Some(Duration::from_millis(42)));
        let unknown = ErrorKind::Upstream(UpstreamFailure {
            model_error_kind: Some(ModelErrorKind::Other("future-kind".into())),
            retry_after_milliseconds: None,
            transport_failure: Some("future-transport".into()),
        });
        assert_eq!(unknown.transport_failure(), None);
        assert_eq!(unknown.model_error_kind(), Some(AiErrorKind::Unknown));
        assert!(matches!(&unknown, ErrorKind::Upstream(failure)
            if failure.transport_failure.as_deref() == Some("future-transport")));
    }

    #[test]
    fn lifecycle_errors_have_no_upstream_retry_facts() {
        for kind in [
            ErrorKind::Cancelled,
            ErrorKind::DeadlineExceeded,
            ErrorKind::Trapped,
        ] {
            assert!(!kind.is_upstream_failure());
            assert_eq!(kind.model_error_kind(), None);
            assert_eq!(kind.retry_after(), None);
            assert_eq!(kind.transport_failure(), None);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Infer,
    Compact,
    Search,
    MediaImage,
    Auth,
    Discover,
    Allowance,
    ConfigValidation,
    ConnectionCheck,
}

impl Operation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Infer => "infer",
            Self::Compact => "compact",
            Self::Search => "search",
            Self::MediaImage => "media_image",
            Self::Auth => "auth",
            Self::Discover => "discover",
            Self::Allowance => "allowance",
            Self::ConfigValidation => "config_validation",
            Self::ConnectionCheck => "connection_check",
        }
    }

    /// Optional operations require an advertised capability; connection checks
    /// are required for every owned provider profile and channel.
    pub const fn required_capability(self) -> Option<Capability> {
        match self {
            Self::Infer => Some(Capability::Infer),
            Self::Compact => Some(Capability::Compact),
            Self::Search => Some(Capability::Search),
            Self::MediaImage => Some(Capability::MediaImage),
            Self::Auth => Some(Capability::AuthOauth),
            Self::Discover => Some(Capability::ModelDiscovery),
            Self::Allowance => Some(Capability::Allowance),
            Self::ConfigValidation => Some(Capability::ConfigValidation),
            Self::ConnectionCheck => None,
        }
    }
}

impl From<types::OperationKind> for Operation {
    fn from(value: types::OperationKind) -> Self {
        match value {
            types::OperationKind::Infer => Self::Infer,
            types::OperationKind::Compact => Self::Compact,
            types::OperationKind::Search => Self::Search,
            types::OperationKind::MediaImage => Self::MediaImage,
            types::OperationKind::Auth => Self::Auth,
            types::OperationKind::Discover => Self::Discover,
            types::OperationKind::Allowance => Self::Allowance,
            types::OperationKind::ConfigValidation => Self::ConfigValidation,
            types::OperationKind::ConnectionCheck => Self::ConnectionCheck,
        }
    }
}

impl From<Operation> for types::OperationKind {
    fn from(value: Operation) -> Self {
        match value {
            Operation::Infer => Self::Infer,
            Operation::Compact => Self::Compact,
            Operation::Search => Self::Search,
            Operation::MediaImage => Self::MediaImage,
            Operation::Auth => Self::Auth,
            Operation::Discover => Self::Discover,
            Operation::Allowance => Self::Allowance,
            Operation::ConfigValidation => Self::ConfigValidation,
            Operation::ConnectionCheck => Self::ConnectionCheck,
        }
    }
}

/// Boolean operation metadata: return a fresh account challenge without publishing a quota sample.
pub const ACCOUNT_HOLD_LINKS_METADATA_KEY: &str = "account_hold_links";

pub const TRANSPORT_PREFERENCE_METADATA_KEY: &str = "transport_preference";

/// Host-selected transport for the current attempt. The guest obeys this
/// choice but never changes it or performs transport fallback on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportPreference {
    #[default]
    Automatic,
    HttpOnly,
}

impl TransportPreference {
    pub const fn as_metadata_value(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::HttpOnly => "http-only",
        }
    }
}

/// Immutable, operation-scoped view of one provider connection. The host has
/// already applied credential and origin authorization before constructing it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    /// Stable supplier profile identity selected by the host.
    pub provider_id: String,
    pub channel: String,
    pub base_url: String,
    /// Configured egress hint or guest-selected identity. Private identities
    /// remain opaque and need not resolve to a host codec.
    pub protocol: String,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default)]
    pub credentials: BTreeMap<String, Value>,
    pub model: Option<String>,
    pub model_metadata: Option<ModelMetadata>,
    /// Host-filtered inbound headers for this operation only: standard public
    /// headers plus safe names explicitly requested by the selected channel.
    #[serde(default)]
    pub client_headers: Vec<(String, String)>,
    /// Host-owned non-secret request/session metadata.
    #[serde(default)]
    pub operation_metadata: BTreeMap<String, Value>,
}

/// 目录和上游发现共用同一份旧格式转换。调用方优先读取显式 reasoning_efforts。
/// 供应商必须来自已验证的目录作用域，不能信任行内自报的 provider_id。
pub fn legacy_reasoning_efforts<'a>(
    catalog_provider: Option<&str>,
    object: &'a serde_json::Map<String, Value>,
) -> Option<std::borrow::Cow<'a, Value>> {
    use std::borrow::Cow;
    use stravia_protocol_contract::thinking::effort_is_off;

    let options = object.get("reasoning_options")?;
    let options = options
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(options));
    let values = options
        .iter()
        .find(|option| option["type"] == "effort")?
        .get("values")?;
    // toggle 和 effort 是独立声明；只合并已核实支持关闭的型号，不能把所有开关当作 none。
    let verified = matches!(
        (catalog_provider, object.get("id").and_then(Value::as_str)),
        (
            Some("deepseek"),
            Some(
                "deepseek-flash"
                    | "deepseek-v4-flash"
                    | "deepseek-v4-flash-vision-exp"
                    | "deepseek-v4-pro"
            )
        ) | (Some("ollama-cloud"), Some("minimax-m3"))
            | (
                Some("amazon-bedrock"),
                Some(
                    "amazon.nova-2-lite-v1:0"
                        | "us.amazon.nova-2-lite-v1:0"
                        | "eu.amazon.nova-2-lite-v1:0"
                        | "global.amazon.nova-2-lite-v1:0"
                        | "jp.amazon.nova-2-lite-v1:0"
                )
            )
    );
    if verified
        && object.get("reasoning").and_then(Value::as_bool) != Some(false)
        && options.iter().any(|option| option["type"] == "toggle")
        && let Some(levels) = values.as_array()
        && levels.iter().filter_map(Value::as_str).any(|level| {
            stravia_protocol_contract::thinking::ThinkingLevel::from_wire(level).is_ok()
        })
        && !levels.iter().filter_map(Value::as_str).any(effort_is_off)
    {
        let mut levels = levels.clone();
        levels.insert(0, "none".into());
        return Some(Cow::Owned(Value::Array(levels)));
    }
    Some(Cow::Borrowed(values))
}

fn positive_output(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|n| *n > 0)
}

/// 仅在发现阶段解析厂商别名。已保存的模型只读取 limit.output。
pub fn discovered_output(metadata: &BTreeMap<String, Value>) -> Option<u32> {
    discovered_output_fields(metadata)
        .find_map(positive_output)
        .or_else(|| metadata.get("max_tokens").and_then(positive_output))
}

/// 旧快照的 max_tokens 仅在可信来源且没有更明确的输出声明时才是型号上限。
pub fn legacy_discovered_output(
    metadata: &BTreeMap<String, Value>,
    trusted_max_tokens: bool,
) -> Option<u32> {
    let mut fields = discovered_output_fields(metadata).peekable();
    if fields.peek().is_some() {
        return fields.find_map(positive_output);
    }
    trusted_max_tokens
        .then(|| metadata.get("max_tokens").and_then(positive_output))
        .flatten()
}

/// 区分仅发现 ID 与原生输出已明确变为未知（例如 0）。
pub fn declares_output(metadata: &BTreeMap<String, Value>) -> bool {
    metadata.contains_key("max_tokens") || discovered_output_fields(metadata).next().is_some()
}

fn discovered_output_fields(metadata: &BTreeMap<String, Value>) -> impl Iterator<Item = &Value> {
    [
        metadata.get("limit").and_then(|v| v.get("output")),
        metadata.get("outputTokenLimit"),
        metadata.get("maxOutputTokens"),
        metadata
            .get("top_provider")
            .and_then(|v| v.get("max_completion_tokens")),
        metadata.get("max_output_tokens"),
        metadata.get("max_completion_tokens"),
    ]
    .into_iter()
    .flatten()
}

impl ProviderSnapshot {
    fn model_limit(&self) -> Option<&Value> {
        self.model_metadata.as_ref()?.extensions.get("limit")
    }

    fn model_context_limit(&self) -> Option<u64> {
        self.model_limit()?
            .get("context")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
    }

    /// 只读本次 Target 的有效规格；原生字段可能已被手动覆盖或清空，且不超过已知上下文窗口。
    pub fn model_output_limit(&self) -> Option<u32> {
        let output = positive_output(self.model_limit()?.get("output")?);
        stravia_protocol_contract::protocol::ir::clamp_max_output_tokens(
            output,
            self.model_context_limit(),
        )
    }

    /// 返回本次 Target 的硬输出上限：优先使用已按上下文钳制的有效 `limit.output`；
    /// 未登记 `limit.output` 时回退到已知 `limit.context`（超出 `u32::MAX` 时饱和到 `u32::MAX`）。
    pub fn hard_output_limit(&self) -> Option<u32> {
        self.model_output_limit().or_else(|| {
            self.model_context_limit()
                .map(|context| u32::try_from(context).unwrap_or(u32::MAX))
        })
    }

    pub fn output_budget(&self, explicit: Option<u32>) -> u32 {
        let output = self.model_output_limit();
        let context = self.model_context_limit();
        if let Some(value) = explicit {
            let capped = stravia_protocol_contract::protocol::ir::clamp_max_output_tokens(
                Some(value),
                context,
            )
            .unwrap_or(value);
            return output.map_or(capped, |limit| capped.min(limit));
        }
        stravia_protocol_contract::protocol::ir::default_max_output_tokens(output, context)
    }

    pub fn transport_preference(&self) -> TransportPreference {
        match self
            .operation_metadata
            .get(TRANSPORT_PREFERENCE_METADATA_KEY)
            .and_then(Value::as_str)
        {
            Some("http-only") => TransportPreference::HttpOnly,
            _ => TransportPreference::Automatic,
        }
    }

    #[doc(hidden)]
    pub fn encode_for_host(&self) -> Result<types::ProviderSnapshot, PluginError> {
        Ok(types::ProviderSnapshot {
            provider_id: self.provider_id.clone(),
            channel: self.channel.clone(),
            base_url: self.base_url.clone(),
            protocol: self.protocol.clone(),
            options: encode_body(&self.options)?,
            secrets: encode_body(&self.credentials)?,
            model: self.model.clone(),
            model_metadata: self.model_metadata.as_ref().map(encode_body).transpose()?,
            client_headers: self.client_headers.clone(),
            operation_metadata: encode_body(&self.operation_metadata)?,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub id: Option<String>,
    pub family: Option<String>,
    pub selector: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    /// External full-search plugins are single-shot. The SDK rejects a
    /// non-empty continuation before invoking guest code.
    pub continuation: Option<String>,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    pub language: Option<String>,
    pub max_sources: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchSource {
    /// Stable source id used by report citation markers such as `[sc:{id}]`.
    pub id: String,
    pub url: String,
    pub title: Option<String>,
    pub snippet: Option<String>,
    pub published_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub answer: String,
    pub sources: Vec<SearchSource>,
    #[serde(default)]
    pub limitations: Vec<String>,
    /// Canonical Usage JSON when the upstream reported it; absent remains
    /// unknown and must never be replaced with fabricated zeros.
    pub usage: Option<stravia_protocol_contract::protocol::ir::Usage>,
}

mod base64_bytes {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserializer, Serializer, de::Error as _};

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = <String as serde::Deserialize>::deserialize(deserializer)?;
        STANDARD
            .decode(encoded)
            .map_err(|_| D::Error::custom("media bytes must be canonical base64"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaReference {
    pub media_type: String,
    /// Decoded media bytes. The canonical JSON wire uses one padded base64 string.
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaImageAspectRatio {
    #[serde(rename = "1:1")]
    Square,
    #[serde(rename = "2:3")]
    Portrait2x3,
    #[serde(rename = "3:2")]
    Landscape3x2,
    #[serde(rename = "3:4")]
    Portrait,
    #[serde(rename = "4:3")]
    Landscape,
    #[serde(rename = "9:16")]
    Tall,
    #[serde(rename = "16:9")]
    Wide,
}

impl MediaImageAspectRatio {
    /// Canonical colon-separated aspect ratio string (`"1:1"`, `"2:3"`, etc.).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Square => "1:1",
            Self::Portrait2x3 => "2:3",
            Self::Landscape3x2 => "3:2",
            Self::Portrait => "3:4",
            Self::Landscape => "4:3",
            Self::Tall => "9:16",
            Self::Wide => "16:9",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaImageResolution {
    #[serde(rename = "1K")]
    OneK,
    #[serde(rename = "2K")]
    TwoK,
    #[serde(rename = "4K")]
    FourK,
}

/// Requested background transparency mode for image generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaImageBackground {
    Auto,
    Opaque,
    Transparent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaImageRequest {
    pub prompt: String,
    #[serde(default)]
    pub references: Vec<MediaReference>,
    pub aspect_ratio: Option<MediaImageAspectRatio>,
    pub resolution: Option<MediaImageResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<MediaImageBackground>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaArtifact {
    pub media_type: String,
    /// Decoded media bytes. The canonical JSON wire uses one padded base64 string.
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    pub upstream_ref: Option<String>,
    /// Real upstream/decoded dimensions, format, and other non-secret facts.
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaImageResponse {
    pub artifacts: Vec<MediaArtifact>,
    pub revised_prompt: Option<String>,
    /// Confirmed canonical upstream usage when reported; absence remains
    /// unknown and must not be converted to zero.
    pub usage: Option<stravia_protocol_contract::protocol::ir::Usage>,
}

#[cfg(test)]
mod media_bytes_tests {
    use super::{MediaArtifact, MediaReference};
    use std::collections::BTreeMap;

    #[test]
    fn media_bytes_use_one_strict_base64_wire_shape() {
        let reference = MediaReference {
            media_type: "image/png".into(),
            bytes: vec![0, 1, 2, 255],
        };
        let encoded = serde_json::to_value(&reference).expect("encode media reference");
        assert_eq!(encoded["bytes"], "AAEC/w==");
        let decoded: MediaReference =
            serde_json::from_value(encoded).expect("decode media reference");
        assert_eq!(decoded.bytes, reference.bytes);
        assert!(
            serde_json::from_value::<MediaReference>(serde_json::json!({
                "media_type": "image/png",
                "bytes": [0, 1, 2, 255]
            }))
            .is_err()
        );

        let artifact = MediaArtifact {
            media_type: "image/png".into(),
            bytes: vec![255, 0],
            upstream_ref: None,
            metadata: BTreeMap::new(),
        };
        let encoded = serde_json::to_value(artifact).expect("encode media artifact");
        assert_eq!(encoded["bytes"], "/wA=");
        assert!(
            serde_json::from_value::<MediaArtifact>(serde_json::json!({
                "media_type": "image/png",
                "bytes": [255, 0],
                "upstream_ref": null,
                "metadata": {}
            }))
            .is_err()
        );
    }
}

#[cfg(test)]
mod auth_response_tests {
    use super::AuthResponse;

    #[test]
    fn authorization_state_is_optional_on_the_wire() {
        // 该字段之前构建的插件不输出 state，宿主仍须解码并沿用自身 state。
        let legacy: AuthResponse = serde_json::from_value(serde_json::json!({
            "status": "authorization",
            "url": "https://example.com/authorize",
            "user_code": null,
            "verification_uri": null,
            "interval_seconds": null
        }))
        .expect("decode legacy authorization");
        let AuthResponse::Authorization { state, .. } = legacy else {
            panic!("expected authorization");
        };
        assert_eq!(state, None);

        // 不替换 state 的插件输出与旧线上形态一致，旧宿主解码不受影响。
        let encoded = serde_json::to_value(AuthResponse::Authorization {
            url: "https://example.com/authorize".into(),
            user_code: None,
            verification_uri: None,
            interval_seconds: None,
            state: None,
        })
        .expect("encode authorization");
        assert!(encoded.get("state").is_none());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthStep {
    Start { redirect_uri: String, state: String },
    Exchange { callback_url: String },
    ManualInput { value: String },
    RefreshToken { refresh_token: String },
    Poll,
    Refresh,
    Revoke,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRequest {
    pub step: AuthStep,
}

/// A non-secret, session-bound choice after a manual authorization step.
/// The host displays the labels and sends one offered value as `ManualInput`.
/// Guests must check that value against the original private session snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChoice {
    pub label: crate::LocalizedText,
    pub description: crate::LocalizedText,
    pub options: Vec<crate::EnumOption>,
}

/// Closed set of safe session failure codes carried in the diagnostic slot.
/// HTTP facts and error kinds remain independent of this presentation hint.
pub mod auth_failure {
    pub const CODE_EXCHANGE: &str = "AUTH_CODE_EXCHANGE_FAILED";
    pub const PROFILE: &str = "AUTH_PROFILE_FAILED";
    pub const PERMISSIONS: &str = "AUTH_PERMISSIONS_FAILED";
    pub const IDENTITY: &str = "AUTH_IDENTITY_MISMATCH";
    pub const LICENSES: &str = "AUTH_LICENSES_FAILED";
    pub const LICENSE_DENIED: &str = "AUTH_LICENSE_DENIED";
    pub const LICENSE_SELECTION: &str = "AUTH_LICENSE_SELECTION_REQUIRED";
    pub const SERVICE_DISABLED: &str = "AUTH_LICENSE_SERVICE_DISABLED";
    pub const NO_LICENSE: &str = "AUTH_NO_LICENSE";
    pub const CALLBACK: &str = "AUTH_CALLBACK_URL_INVALID";
    pub const STATE: &str = "AUTH_CALLBACK_STATE_MISMATCH";
    pub const DENIED: &str = "AUTH_ACCESS_DENIED";

    /// Only project exact codes consistent with the guest's error kind and HTTP facts.
    /// Mismatches fall back to the host's generic authentication error handling.
    pub fn recognized(
        message: &str,
        kind: &crate::ErrorKind,
        status: Option<u16>,
    ) -> Option<&'static str> {
        use crate::ErrorKind::{Auth, Invalid, InvalidResponse, Upstream};
        match (message, kind, status) {
            (SERVICE_DISABLED, Upstream(_), Some(403)) => Some(SERVICE_DISABLED),
            (LICENSE_DENIED, Upstream(_), Some(401 | 403)) => Some(LICENSE_DENIED),
            (NO_LICENSE, Invalid, None) => Some(NO_LICENSE),
            (LICENSE_SELECTION, Invalid, None) => Some(LICENSE_SELECTION),
            (IDENTITY, Auth, None) => Some(IDENTITY),
            (CALLBACK, Invalid | Auth, None) => Some(CALLBACK),
            (STATE, Auth, None) => Some(STATE),
            (DENIED, Auth, None) => Some(DENIED),
            (LICENSES, Upstream(_) | InvalidResponse, _) => Some(LICENSES),
            (CODE_EXCHANGE, Upstream(_) | Auth, _) => Some(CODE_EXCHANGE),
            (PROFILE, Upstream(_) | Auth, _) => Some(PROFILE),
            (PERMISSIONS, Upstream(_) | Auth, _) => Some(PERMISSIONS),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuthResponse {
    /// Continue an interactive manual step without publishing credentials.
    Choice(AuthChoice),
    Authorization {
        url: String,
        user_code: Option<String>,
        verification_uri: Option<String>,
        interval_seconds: Option<u32>,
        /// Replaces the host-proposed `AuthStep::Start.state` when the upstream
        /// requires a specific format; the host then validates the callback
        /// against this value. Only URL-unreserved ASCII (`A-Z a-z 0-9 - . _ ~`),
        /// 1..=256 bytes. `None`, and payloads from guests built before this
        /// field existed, keep the host-proposed state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
    },
    Pending {
        retry_after_seconds: Option<u32>,
    },
    Credentials {
        values: BTreeMap<String, Value>,
        expires_at_unix_ms: Option<i64>,
    },
    Revoked,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverRequest {
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: String,
    pub family: Option<String>,
    pub selector: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverResponse {
    pub models: Vec<DiscoveredModel>,
    pub next_cursor: Option<String>,
}

/// Input of the `sync-catalog` export, serialized as the canonical payload
/// body. The host owns persistence; the guest owns fetching, validation, and
/// profile derivation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSyncRequest {
    /// Host-configured catalog service base URL (e.g. `https://models.stravia.cn`).
    pub catalog_base_url: String,
    /// `true` = fetch a fresh remote snapshot, unless the announced revision
    /// already equals `snapshot_revision` (then `snapshot_body` is reused);
    /// `false` = derive profiles from `snapshot_body`, falling back to the
    /// guest's embedded bootstrap list.
    #[serde(default)]
    pub refresh_remote: bool,
    /// Last-good `providers.json` body persisted by the host, when any.
    #[serde(default)]
    pub snapshot_body: Option<String>,
    /// Revision of `snapshot_body`, echoed in the outcome when present.
    #[serde(default)]
    pub snapshot_revision: Option<String>,
    /// `generated_at` of `snapshot_body`, echoed in the outcome when present.
    #[serde(default)]
    pub snapshot_generated_at: Option<String>,
    /// When set, also fetch `providers/{id}/models.json` and return it as
    /// `scope_body`. A missing scope is `provider-not-found`, not an empty
    /// success.
    #[serde(default)]
    pub scope_provider_id: Option<String>,
}

/// Result of `sync-catalog`: the snapshot revision plus the complete
/// replacement Provider Profile set owned by this vendor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSyncOutcome {
    /// Revision of the snapshot the profiles were derived from (`"bootstrap"`
    /// for the embedded bootstrap set).
    pub revision: String,
    /// Upstream `generated_at` timestamp of the snapshot, when known.
    #[serde(default)]
    pub generated_at: Option<String>,
    /// Freshly fetched `providers.json` body for the host to persist as
    /// last-good. Absent when profiles came from the supplied/embedded data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_body: Option<String>,
    /// Fetched `providers/{scope_provider_id}/models.json` body for the host
    /// to cache. Absent when no scope was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_body: Option<String>,
    /// Complete replacement Provider Profile set owned by this vendor.
    pub providers: Vec<crate::descriptor::ProviderDescriptor>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AllowanceRequest {
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<AllowanceResetRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceResetRequest {
    pub grant_id: String,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceResets {
    pub remaining: u32,
    pub grants: Vec<AllowanceResetGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceResetGrant {
    pub id: String,
    pub label: Option<String>,
    pub remaining: u32,
    pub expires_at_unix_ms: Option<i64>,
    pub usable: bool,
    pub unavailable_reason: Option<AllowanceResetUnavailableReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceResetUnavailableReason {
    Expired,
    NotStarted,
    Paused,
    NotLimited,
    Cooldown,
    Ineligible,
    Exhausted,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceResetResult {
    pub request_id: String,
    pub outcome: AllowanceResetOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceResetOutcome {
    Reset,
    AlreadyUsed,
    NotLimited,
    Cooldown,
    Ineligible,
    Unavailable,
}

/// Opt-in allowance diagnostics carried in `PluginError.message`. The host
/// matches exact codes and HTTP facts, never arbitrary upstream text.
pub mod allowance_failure {
    pub const VISIBILITY_DISABLED: &str = "ALLOWANCE_VISIBILITY_DISABLED";
    pub const NO_DATA: &str = "ALLOWANCE_NO_DATA";
    pub const PERMISSION_DENIED: &str = "ALLOWANCE_PERMISSION_DENIED";
    pub const INVALID_RESPONSE: &str = "ALLOWANCE_INVALID_RESPONSE";
    pub const UNAUTHENTICATED: &str = "ALLOWANCE_UNAUTHENTICATED";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceAmount {
    /// Decimal string, preserving upstream precision and avoiding currency
    /// conversion or accidental binary-float merging.
    pub value: String,
    pub unit: String,
    /// ISO currency code when the amount is monetary. Unknown currencies stay
    /// distinct and are never converted or merged by the plugin boundary.
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceItem {
    pub key: String,
    pub label: String,
    pub kind: String,
    pub used: Option<AllowanceAmount>,
    pub remaining: Option<AllowanceAmount>,
    pub limit: Option<AllowanceAmount>,
    /// Decimal percentage string when the upstream reports one.
    pub used_percent: Option<String>,
    pub window_seconds: Option<u64>,
    pub resets_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_allowed: Option<bool>,
    pub condition: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelAllowance {
    pub model: String,
    pub allowances: Vec<AllowanceItem>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceVerificationKind {
    #[default]
    Verify,
    Appeal,
}

/// Account verification or appeal required by the upstream service before
/// allowance data can be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowanceVerification {
    #[serde(default)]
    pub kind: AllowanceVerificationKind,
    /// Absolute HTTP(S) URL where the user can verify their account or submit an appeal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional absolute HTTP(S) documentation URL explaining the requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowanceResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets: Option<AllowanceResets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_result: Option<AllowanceResetResult>,
    #[serde(default)]
    pub allowances: Vec<AllowanceItem>,
    #[serde(default)]
    pub models: Vec<ModelAllowance>,
    pub plan_label: Option<String>,
    /// One human-readable identity of the upstream account (email, else
    /// username, else nickname). Never an opaque ID, token, or organization.
    /// Absent when the upstream cannot report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// How this account is billed, only when the plugin can establish it from
    /// the upstream response or from the vendor's published plan prices.
    /// Absent means unknown, never "pay as you go".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<AllowanceBilling>,
    /// Upstream account verification or appeal required before allowances can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<AllowanceVerification>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceBillingKind {
    /// Charged per use against a balance or credit; no recurring plan fee.
    Usage,
    /// A recurring plan fee, with or without a known price.
    Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceBillingPeriod {
    Month,
    Year,
}

/// A recurring plan fee as the vendor publishes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowanceBillingPrice {
    /// Positive decimal string for one billing period.
    pub amount: String,
    /// ISO 4217 code. The host never converts between currencies.
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowanceBilling {
    pub kind: AllowanceBillingKind,
    /// Billing cycle of `price`; only meaningful for a subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<AllowanceBillingPeriod>,
    /// Plan fee for one `period`. A plugin fills it only when the plan is
    /// identified and the vendor publishes one fixed price for it; otherwise
    /// it stays absent and the user enters the amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<AllowanceBillingPrice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigValidationMode {
    /// Standard save/preview validation and optional option normalization/upgrade.
    #[default]
    Standard,
    /// Validate candidate values produced by the Platform Task Model for a
    /// `ConfigGroup`. Returning non-empty `issues` rejects the candidate;
    /// `fallback_options` may carry a deterministic plugin-owned fallback.
    GeneratedGroup { group_id: String },
    /// Produce deterministic plugin-owned fallback values for a `ConfigGroup`
    /// when Platform Task Model execution fails without a candidate payload.
    FallbackGroup { group_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigValidationRequest {
    pub options: BTreeMap<String, Value>,
    #[serde(default)]
    pub mode: ConfigValidationMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub field: Option<String>,
    pub code: String,
    pub message: crate::LocalizedText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigValidationResponse {
    #[serde(default)]
    pub issues: Vec<ValidationIssue>,
    /// Normalized host base URL derived from validated config fields. Core may
    /// present and persist it through the generic provider configuration flow.
    pub proposed_base_url: Option<String>,
    /// Normalized or upgraded option values to merge into persisted provider
    /// options when validation succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_options: Option<BTreeMap<String, Value>>,
    /// Deterministic fallback values for `GeneratedGroup` / `FallbackGroup`
    /// validation requests when LLM output fails or is rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_options: Option<BTreeMap<String, Value>>,
}

/// An explicit check does not generate output, synchronize models, or bind an account.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionCheckRequest {}

/// Evidence from the actual request, not from attaching an authorization header.
/// A protected account read at a fixed origin only verifies credentials; a public
/// API response at the configured endpoint only verifies that endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionCheckVerification {
    Endpoint,
    Credentials,
    EndpointAndCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionCheckResponse {
    pub verified: ConnectionCheckVerification,
}

/// Fully decoded operation input. Every operation has a fixed concrete type;
/// no plugin-facing arbitrary byte escape hatch exists.
#[derive(Debug, Clone)]
pub enum OperationInput {
    InferHandle {
        provider: ProviderSnapshot,
        handle: crate::codec::RequestHandle,
    },
    Infer {
        provider: ProviderSnapshot,
        request: AiRequest,
    },
    Compact {
        provider: ProviderSnapshot,
        request: AiRequest,
    },
    Search {
        provider: ProviderSnapshot,
        request: SearchRequest,
    },
    MediaImage {
        provider: ProviderSnapshot,
        request: MediaImageRequest,
    },
    Auth {
        provider: ProviderSnapshot,
        request: AuthRequest,
    },
    Discover {
        provider: ProviderSnapshot,
        request: DiscoverRequest,
    },
    Allowance {
        provider: ProviderSnapshot,
        request: AllowanceRequest,
    },
    ConfigValidation {
        provider: ProviderSnapshot,
        request: ConfigValidationRequest,
    },
    ConnectionCheck {
        provider: ProviderSnapshot,
        request: ConnectionCheckRequest,
    },
}

impl OperationInput {
    pub fn operation(&self) -> Operation {
        match self {
            Self::Infer { .. } | Self::InferHandle { .. } => Operation::Infer,
            Self::Compact { .. } => Operation::Compact,
            Self::Search { .. } => Operation::Search,
            Self::MediaImage { .. } => Operation::MediaImage,
            Self::Auth { .. } => Operation::Auth,
            Self::Discover { .. } => Operation::Discover,
            Self::Allowance { .. } => Operation::Allowance,
            Self::ConfigValidation { .. } => Operation::ConfigValidation,
            Self::ConnectionCheck { .. } => Operation::ConnectionCheck,
        }
    }

    pub fn provider(&self) -> &ProviderSnapshot {
        match self {
            Self::InferHandle { provider, .. }
            | Self::Infer { provider, .. }
            | Self::Compact { provider, .. }
            | Self::Search { provider, .. }
            | Self::MediaImage { provider, .. }
            | Self::Auth { provider, .. }
            | Self::Discover { provider, .. }
            | Self::Allowance { provider, .. }
            | Self::ConfigValidation { provider, .. }
            | Self::ConnectionCheck { provider, .. } => provider,
        }
    }

    #[doc(hidden)]
    pub fn encode_for_host(
        &self,
    ) -> Result<(types::OperationKind, types::OperationInput), PluginError> {
        let (provider, payload) = match self {
            Self::InferHandle { provider, handle } => (provider, encode_canonical(&handle.0)?),
            Self::Infer { provider, request } | Self::Compact { provider, request } => {
                (provider, encode_canonical(request)?)
            }
            Self::Search { provider, request } => (provider, encode_canonical(request)?),
            Self::MediaImage { provider, request } => (provider, encode_canonical(request)?),
            Self::Auth { provider, request } => (provider, encode_canonical(request)?),
            Self::Discover { provider, request } => (provider, encode_canonical(request)?),
            Self::Allowance { provider, request } => (provider, encode_canonical(request)?),
            Self::ConfigValidation { provider, request } => (provider, encode_canonical(request)?),
            Self::ConnectionCheck { provider, request } => (provider, encode_canonical(request)?),
        };
        let operation = self.operation().into();
        Ok((
            operation,
            types::OperationInput {
                provider: provider.encode_for_host()?,
                input: payload,
            },
        ))
    }

    fn decode(
        operation: Operation,
        channel: &str,
        input: types::OperationInput,
    ) -> Result<Self, PluginError> {
        let provider = decode_provider(&input.provider)?;
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "provider snapshot channel does not match execute channel",
            ));
        }
        Ok(match operation {
            Operation::Infer if input.input.body.first().is_some_and(u8::is_ascii_digit) => {
                Self::InferHandle {
                    provider,
                    handle: crate::codec::RequestHandle(decode_body(&input.input)?),
                }
            }
            Operation::Infer => Self::Infer {
                provider,
                request: decode_request(&input.input)?,
            },
            Operation::Compact => Self::Compact {
                provider,
                request: decode_request(&input.input)?,
            },
            Operation::Search => {
                let request: SearchRequest = decode_body(&input.input)?;
                if request.continuation.is_some() {
                    return Err(error(
                        ErrorKind::Invalid,
                        "external vendor search does not support continuation",
                    ));
                }
                Self::Search { provider, request }
            }
            Operation::MediaImage => Self::MediaImage {
                provider,
                request: decode_body(&input.input)?,
            },
            Operation::Auth => Self::Auth {
                provider,
                request: decode_body(&input.input)?,
            },
            Operation::Discover => Self::Discover {
                provider,
                request: decode_body(&input.input)?,
            },
            Operation::Allowance => Self::Allowance {
                provider,
                request: decode_body(&input.input)?,
            },
            Operation::ConfigValidation => Self::ConfigValidation {
                provider,
                request: decode_body(&input.input)?,
            },
            Operation::ConnectionCheck => Self::ConnectionCheck {
                provider,
                request: decode_body(&input.input)?,
            },
        })
    }
}

#[derive(Debug, Clone)]
pub enum OperationOutput {
    Infer(Box<AiResponse>),
    /// Opaque pre-serialized canonical `AiResponse` JSON bytes returned by guests
    /// that forward host-decoded responses without deserializing them. On the host,
    /// `OperationOutput::decode_for_host` always materializes [`Self::Infer`].
    #[doc(hidden)]
    InferRaw(Vec<u8>),
    Compact(NativeCompactionResponse),
    Search(SearchResponse),
    MediaImage(MediaImageResponse),
    Auth(AuthResponse),
    Discover(DiscoverResponse),
    Allowance(AllowanceResponse),
    ConfigValidation(ConfigValidationResponse),
    ConnectionCheck(ConnectionCheckResponse),
}

impl OperationOutput {
    #[doc(hidden)]
    pub fn decode_for_host(operation: Operation, bytes: &[u8]) -> Result<Self, PluginError> {
        Ok(match operation {
            Operation::Infer => Self::Infer(decode_json(bytes, "infer result")?),
            Operation::Compact => Self::Compact(decode_json(bytes, "compact result")?),
            Operation::Search => Self::Search(decode_json(bytes, "search result")?),
            Operation::MediaImage => Self::MediaImage(decode_json(bytes, "media image result")?),
            Operation::Auth => Self::Auth(decode_json(bytes, "auth result")?),
            Operation::Discover => Self::Discover(decode_json(bytes, "discover result")?),
            Operation::Allowance => Self::Allowance(decode_json(bytes, "allowance result")?),
            Operation::ConfigValidation => {
                Self::ConfigValidation(decode_json(bytes, "config validation result")?)
            }
            Operation::ConnectionCheck => {
                Self::ConnectionCheck(decode_json(bytes, "connection check result")?)
            }
        })
    }

    fn encode_for(&self, operation: Operation) -> Result<Vec<u8>, PluginError> {
        match (operation, self) {
            (Operation::Infer, Self::Infer(value)) => encode_body(value),
            (Operation::Infer, Self::InferRaw(bytes)) => Ok(bytes.clone()),
            (Operation::Compact, Self::Compact(value)) => encode_body(value),
            (Operation::Search, Self::Search(value)) => encode_body(value),
            (Operation::MediaImage, Self::MediaImage(value)) => encode_body(value),
            (Operation::Auth, Self::Auth(value)) => encode_body(value),
            (Operation::Discover, Self::Discover(value)) => encode_body(value),
            (Operation::Allowance, Self::Allowance(value)) => encode_body(value),
            (Operation::ConfigValidation, Self::ConfigValidation(value)) => encode_body(value),
            (Operation::ConnectionCheck, Self::ConnectionCheck(value)) => encode_body(value),
            _ => Err(error(
                ErrorKind::Invalid,
                "guest returned an output for a different operation",
            )),
        }
    }
}

pub trait VendorGuest {
    fn descriptor() -> VendorDescriptor;

    /// Equivalent to looking up `provider_id` in the static manifest. Guests
    /// with large catalogs can materialize just the matching profile. Return
    /// `None` for runtime registrations; the SDK checks those per snapshot.
    fn provider_descriptor(provider_id: &str) -> Option<crate::descriptor::ProviderDescriptor> {
        Self::descriptor()
            .providers
            .into_iter()
            .find(|profile| profile.provider_id == provider_id)
    }

    /// Required, non-generating upstream connection check for the selected
    /// provider profile and channel. Implementations without a safe read-only
    /// probe must explicitly return `Unsupported`, not generate content or
    /// report local configuration validation as a successful connection.
    fn check_connection(
        host: &GuestHost,
        channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<ConnectionCheckResponse, PluginError>;

    /// Select the egress protocol for a canonical model request. This hook is
    /// pure: host transport, private state, and event imports are unavailable
    /// while it runs. Single-protocol guests inherit the configured protocol.
    fn select_protocol(
        _operation: Operation,
        _channel: &str,
        provider: &ProviderSnapshot,
        _request: &AiRequest,
    ) -> Result<String, PluginError> {
        Ok(provider.protocol.clone())
    }

    fn execute(
        host: &GuestHost,
        operation: Operation,
        channel: &str,
        input: OperationInput,
    ) -> Result<OperationOutput, PluginError>;

    /// Synchronize the vendor-owned runtime catalog. Vendor-scoped rather
    /// than connection-scoped: `http-start` is admitted only for the
    /// configured catalog origin. The default implementation reports
    /// `unsupported` for vendors without a runtime catalog.
    fn sync_catalog(
        _host: &GuestHost,
        _request: CatalogSyncRequest,
    ) -> Result<CatalogSyncOutcome, PluginError> {
        Err(error(
            ErrorKind::Unsupported,
            "vendor does not implement a runtime catalog",
        ))
    }
}

fn decode_provider(value: &types::ProviderSnapshot) -> Result<ProviderSnapshot, PluginError> {
    Ok(ProviderSnapshot {
        provider_id: value.provider_id.clone(),
        channel: value.channel.clone(),
        base_url: value.base_url.clone(),
        protocol: value.protocol.clone(),
        options: decode_json_map(&value.options, "provider options")?,
        credentials: decode_json_map(&value.secrets, "provider credentials")?,
        model: value.model.clone(),
        model_metadata: value
            .model_metadata
            .as_deref()
            .map(|bytes| decode_json(bytes, "model metadata"))
            .transpose()?,
        client_headers: value.client_headers.clone(),
        operation_metadata: decode_json_map(&value.operation_metadata, "operation metadata")?,
    })
}

fn decode_body<T: DeserializeOwned>(payload: &types::CanonicalPayload) -> Result<T, PluginError> {
    Ok(decode_payload(payload)?.body)
}

pub(crate) fn decode_request(payload: &types::CanonicalPayload) -> Result<AiRequest, PluginError> {
    let mut request: AiRequest = decode_body(payload)?;
    request.normalize_parameters();
    Ok(request)
}

fn encode_canonical<T: Serialize>(value: &T) -> Result<types::CanonicalPayload, PluginError> {
    Ok(types::CanonicalPayload {
        format: CANONICAL_FORMAT_VERSION,
        // Only immutable SDK DTO snapshots reach this private encoder.
        body: stravia_protocol_contract::json::to_vec(value)
            .map_err(|_| error(ErrorKind::Invalid, "operation result could not be encoded"))?,
    })
}

fn decode_json<T: DeserializeOwned>(bytes: &[u8], label: &str) -> Result<T, PluginError> {
    serde_json::from_slice(bytes).map_err(|_| error(ErrorKind::Invalid, format!("invalid {label}")))
}

fn decode_json_map(bytes: &[u8], label: &str) -> Result<BTreeMap<String, Value>, PluginError> {
    if bytes.is_empty() {
        Ok(BTreeMap::new())
    } else {
        decode_json(bytes, label)
    }
}

fn encode_body<T: Serialize>(value: &T) -> Result<Vec<u8>, PluginError> {
    serde_json::to_vec(value)
        .map_err(|_| error(ErrorKind::Invalid, "operation result could not be encoded"))
}

#[doc(hidden)]
pub fn descriptor_json<G: VendorGuest>() -> String {
    let descriptor = G::descriptor();
    if descriptor.canonical_format_version != CANONICAL_FORMAT_VERSION {
        panic!("descriptor canonical_format_version does not match SDK");
    }
    serde_json::to_string(&descriptor).expect("guest descriptor must serialize")
}

fn admit_provider<G: VendorGuest>(
    operation: Operation,
    provider: &ProviderSnapshot,
) -> Result<(), PluginError> {
    let profile = G::provider_descriptor(&provider.provider_id)
        .or_else(|| {
            // Profiles registered through `sync-catalog` are echoed back by
            // the host so the guest can admit them on the pure select-protocol
            // path where catalog state is unavailable.
            provider
                .operation_metadata
                .get("vendor_profile")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
        })
        .filter(|profile| profile.provider_id == provider.provider_id)
        .ok_or_else(|| {
            error(
                ErrorKind::Unsupported,
                "vendor does not own the provider profile",
            )
        })?;
    let Some(channel) = profile
        .channels
        .iter()
        .find(|channel| channel.id == provider.channel)
    else {
        return Err(error(
            ErrorKind::Unsupported,
            "provider profile does not implement the selected channel",
        ));
    };
    if operation
        .required_capability()
        .is_some_and(|capability| !channel.capabilities.contains(&capability))
    {
        return Err(error(
            ErrorKind::Unsupported,
            "provider profile channel does not implement the operation",
        ));
    }
    Ok(())
}

#[doc(hidden)]
pub fn dispatch_select_protocol<G: VendorGuest>(
    operation: types::OperationKind,
    channel: String,
    provider: types::ProviderSnapshot,
    request: types::CanonicalPayload,
) -> Result<String, PluginError> {
    let operation = Operation::from(operation);
    if !matches!(operation, Operation::Infer | Operation::Compact) {
        return Err(error(
            ErrorKind::Invalid,
            "protocol selection is only valid for infer and compact",
        ));
    }
    let provider = decode_provider(&provider)?;
    if provider.channel != channel {
        return Err(error(
            ErrorKind::Invalid,
            "provider snapshot channel does not match select-protocol channel",
        ));
    }
    admit_provider::<G>(operation, &provider)?;
    let request = decode_request(&request)?;
    G::select_protocol(operation, &channel, &provider, &request)
}

#[doc(hidden)]
pub fn dispatch_sync_catalog<G: VendorGuest>(
    input: types::CanonicalPayload,
) -> Result<types::CanonicalPayload, PluginError> {
    let request: CatalogSyncRequest = decode_body(&input)?;
    let host = GuestHost::new();
    G::sync_catalog(&host, request).and_then(|outcome| encode_canonical(&outcome))
}

#[doc(hidden)]
pub fn dispatch<G: VendorGuest>(
    operation: types::OperationKind,
    channel: String,
    input: types::OperationInput,
) -> Result<Vec<u8>, PluginError> {
    let operation = Operation::from(operation);
    let input = OperationInput::decode(operation, &channel, input)?;
    admit_provider::<G>(operation, input.provider())?;
    let host = GuestHost::new();
    let output = match input {
        OperationInput::ConnectionCheck { provider, .. } => {
            G::check_connection(&host, &channel, provider).map(OperationOutput::ConnectionCheck)
        }
        input => G::execute(&host, operation, &channel, input),
    }?;
    output.encode_for(operation)
}

/// 为最终 guest 保留导入 world 元数据；低级 WIT 绑定导出也必须调用此宏。
#[doc(hidden)]
#[macro_export]
macro_rules! __link_vendor_imports {
    () => {
        // 必须把真实字节嵌入最终 guest：仅在 SDK 的 rlib 中保留元数据或指针，
        // 无法保证链接器会提取其独立对象。编译期复制不需要任何运行时触摸。
        // 元数据始终来自生成 world；component encoding 会按实际 core imports
        // 裁剪未使用的导入，因此无需手写或维护另一份 WIT 契约。
        #[cfg(target_arch = "wasm32")]
        #[used]
        #[unsafe(link_section = "component-type:stravia-vendor-sdk:state-imports")]
        static __STRAVIA_STATE_IMPORT_COMPONENT_TYPE: [u8; $crate::__STATE_IMPORT_COMPONENT_TYPE
            .len()] = $crate::__STATE_IMPORT_COMPONENT_TYPE;

        #[cfg(target_arch = "wasm32")]
        #[used]
        #[unsafe(link_section = "component-type:stravia-vendor-sdk:codec-imports")]
        static __STRAVIA_CODEC_IMPORT_COMPONENT_TYPE: [u8; $crate::__CODEC_IMPORT_COMPONENT_TYPE
            .len()] = $crate::__CODEC_IMPORT_COMPONENT_TYPE;

        #[cfg(target_arch = "wasm32")]
        #[used]
        #[unsafe(link_section = "component-type:stravia-vendor-sdk:platform-imports")]
        static __STRAVIA_PLATFORM_IMPORT_COMPONENT_TYPE: [u8;
            $crate::__PLATFORM_IMPORT_COMPONENT_TYPE.len()] =
            $crate::__PLATFORM_IMPORT_COMPONENT_TYPE;
    };
}

/// Register one [`VendorGuest`] implementation as the component export.
#[macro_export]
macro_rules! export_vendor {
    ($guest:ty) => {
        $crate::__link_vendor_imports!();

        struct __StraviaVendorExport;

        impl $crate::wit::Guest for __StraviaVendorExport {
            fn descriptor() -> String {
                $crate::guest::descriptor_json::<$guest>()
            }

            fn select_protocol(
                operation: $crate::wit::types::OperationKind,
                channel: String,
                provider: $crate::wit::types::ProviderSnapshot,
                request: $crate::wit::types::CanonicalPayload,
            ) -> Result<String, $crate::wit::types::PluginError> {
                $crate::guest::dispatch_select_protocol::<$guest>(
                    operation,
                    channel,
                    provider,
                    request,
                )
            }

            fn execute(
                operation: $crate::wit::types::OperationKind,
                channel: String,
                input: $crate::wit::types::OperationInput,
            ) -> Result<Vec<u8>, $crate::wit::types::PluginError> {
                $crate::guest::dispatch::<$guest>(operation, channel, input)
            }

            fn sync_catalog(
                input: $crate::wit::types::CanonicalPayload,
            ) -> Result<$crate::wit::types::CanonicalPayload, $crate::wit::types::PluginError>
            {
                $crate::guest::dispatch_sync_catalog::<$guest>(input)
            }
        }

        $crate::bindings::export!(__StraviaVendorExport with_types_in $crate::bindings);
    };
}

#[cfg(test)]
mod profile_admission_tests {
    use super::*;
    use crate::descriptor::{
        ChannelDescriptor, DataCompatibility, NetworkDeclaration, ProviderDescriptor, VendorKind,
    };
    use std::collections::BTreeSet;

    struct MultiProfileGuest;

    impl VendorGuest for MultiProfileGuest {
        fn descriptor() -> VendorDescriptor {
            VendorDescriptor {
                vendor_id: "base".into(),
                version: semver::Version::new(1, 0, 0),
                display_name: "Base".into(),
                description: None,
                icon_svg: None,
                authors: Vec::new(),
                canonical_format_version: CANONICAL_FORMAT_VERSION,
                kind: VendorKind::Fallback,
                supports_tool_feedback: false,
                native_custom_tool: false,
                forwards_responses_image_generation: None,
                egress_shapes: Vec::new(),
                providers: vec![
                    profile("alpha", Capability::Infer),
                    profile("beta", Capability::Search),
                ],
            }
        }

        fn check_connection(
            _host: &GuestHost,
            _channel: &str,
            _provider: ProviderSnapshot,
        ) -> Result<ConnectionCheckResponse, PluginError> {
            unreachable!("admission test never executes the guest")
        }

        fn execute(
            _host: &GuestHost,
            _operation: Operation,
            _channel: &str,
            _input: OperationInput,
        ) -> Result<OperationOutput, PluginError> {
            unreachable!("connection checks must not execute optional operations")
        }
    }

    fn profile(provider_id: &str, capability: Capability) -> ProviderDescriptor {
        let capabilities = BTreeSet::from([capability]);
        ProviderDescriptor {
            provider_id: provider_id.into(),
            catalog_id: None,
            icon_svg: None,
            display_name: provider_id.into(),
            description: None,
            channels: vec![ChannelDescriptor {
                id: "default".into(),
                catalog_id: None,
                name: crate::LocalizedText::english("Default"),
                description: None,
                auth: None,
                protocol: Some("test".into()),
                protocols: Vec::new(),
                static_protocol: None,
                default_base_url: None,
                default_models_source: None,
                consumes_catalog_models: false,
                capabilities: capabilities.clone(),
                client_header_names: BTreeSet::new(),
                inference_caps: Default::default(),
                supports_native_agent_message: false,
                model_capabilities: BTreeSet::new(),
            }],
            capabilities,
            website: None,
            implementation: None,
            image_reference_limits: Default::default(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: Vec::new(),
            config_fields: Vec::new(),
            network: NetworkDeclaration::default(),
            data_compat: DataCompatibility::default(),
        }
    }

    fn snapshot(provider_id: &str) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: provider_id.into(),
            channel: "default".into(),
            base_url: "https://example.invalid".into(),
            protocol: "test".into(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: None,
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn does_not_union_capabilities_across_provider_profiles() {
        let error = admit_provider::<MultiProfileGuest>(Operation::Search, &snapshot("alpha"))
            .expect_err("alpha must not inherit beta search support");
        assert!(matches!(error.kind, ErrorKind::Unsupported));
    }

    #[test]
    fn runtime_profiles_are_scoped_to_the_snapshot_and_never_override_static_profiles() {
        let mut provider = snapshot("clone");
        for (model, channel, capability) in [
            ("first", "default", Capability::Infer),
            ("second", "alternate", Capability::Search),
        ] {
            provider.model = Some(model.into());
            provider.channel = channel.into();
            let mut runtime = profile("clone", capability);
            runtime.channels[0].id = channel.into();
            provider.operation_metadata.insert(
                "vendor_profile".into(),
                serde_json::to_value(runtime).unwrap(),
            );
            assert_eq!(
                admit_provider::<MultiProfileGuest>(Operation::Infer, &provider).is_ok(),
                capability == Capability::Infer
            );
            assert_eq!(
                admit_provider::<MultiProfileGuest>(Operation::Search, &provider).is_ok(),
                capability == Capability::Search
            );
        }
        provider.provider_id = "other".into();
        assert!(admit_provider::<MultiProfileGuest>(Operation::Search, &provider).is_err());

        let mut alpha = snapshot("alpha");
        alpha.operation_metadata.insert(
            "vendor_profile".into(),
            serde_json::to_value(profile("alpha", Capability::Search)).unwrap(),
        );
        assert!(admit_provider::<MultiProfileGuest>(Operation::Search, &alpha).is_err());
    }

    fn dispatch_connection_check(
        provider: ProviderSnapshot,
        channel: &str,
    ) -> Result<Vec<u8>, PluginError> {
        let (operation, input) = OperationInput::ConnectionCheck {
            provider,
            request: ConnectionCheckRequest::default(),
        }
        .encode_for_host()
        .unwrap();
        dispatch::<MultiProfileGuest>(operation, channel.into(), input)
    }

    #[test]
    fn connection_check_dispatch_rejects_unknown_profile() {
        let error = dispatch_connection_check(snapshot("gamma"), "default")
            .expect_err("required checks must not inherit another provider profile");
        assert!(matches!(error.kind, ErrorKind::Unsupported));
    }

    #[test]
    fn connection_check_dispatch_rejects_unknown_channel() {
        let mut provider = snapshot("alpha");
        provider.channel = "other".into();
        let error = dispatch_connection_check(provider, "other")
            .expect_err("required checks must not inherit another channel");
        assert!(matches!(error.kind, ErrorKind::Unsupported));
    }

    #[test]
    fn connection_check_dispatch_rejects_snapshot_channel_mismatch() {
        let error = dispatch_connection_check(snapshot("alpha"), "other")
            .expect_err("required checks must use the snapshot channel");
        assert!(matches!(error.kind, ErrorKind::Invalid));
    }

    #[test]
    fn optional_operation_dispatch_still_requires_capability() {
        let (operation, input) = OperationInput::Search {
            provider: snapshot("alpha"),
            request: SearchRequest {
                query: "test".into(),
                continuation: None,
                allowed_domains: Vec::new(),
                language: None,
                max_sources: None,
            },
        }
        .encode_for_host()
        .unwrap();
        let error = dispatch::<MultiProfileGuest>(operation, "default".into(), input)
            .expect_err("required connection checks must not admit optional search");
        assert!(matches!(error.kind, ErrorKind::Unsupported));
    }

    #[test]
    fn validation_issues_require_localized_message_objects() {
        let valid = serde_json::json!({
            "issues": [{"field": "token", "code": "required", "message": {
                "en-US": "Required", "zh-CN": "必填"
            }}],
            "proposed_base_url": null
        });
        let parsed: ConfigValidationResponse = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.issues[0].message.english_text(), "Required");
        for message in [
            serde_json::json!("Required"),
            serde_json::json!({"zh-CN": "必填"}),
            serde_json::json!({"en-US": " "}),
            serde_json::json!({"en-US": "Required", "bad_tag": "Invalid"}),
        ] {
            let mut invalid = valid.clone();
            invalid["issues"][0]["message"] = message;
            assert!(serde_json::from_value::<ConfigValidationResponse>(invalid).is_err());
        }
    }

    #[test]
    fn rejects_provider_profiles_the_vendor_does_not_own() {
        let error = admit_provider::<MultiProfileGuest>(Operation::Infer, &snapshot("gamma"))
            .expect_err("unknown profile must be rejected");
        assert!(matches!(error.kind, ErrorKind::Unsupported));
    }

    #[test]
    fn upstream_vendor_invalid_request_roundtrips_signal_and_kind() {
        let kind = ErrorKind::upstream_vendor_invalid_request();
        assert!(kind.is_vendor_invalid_request());
        assert!(kind.is_upstream_failure());
        assert_eq!(
            kind.model_error_kind(),
            Some(stravia_protocol_contract::protocol::ir::AiErrorKind::InvalidRequest)
        );
        assert_eq!(kind.retry_after(), None);
        assert!(kind.account_hold_signal().is_none());

        let normal_invalid = ErrorKind::upstream(
            Some(stravia_protocol_contract::protocol::ir::AiErrorKind::InvalidRequest),
            None,
        );
        assert!(!normal_invalid.is_vendor_invalid_request());
    }

    #[test]
    fn provider_snapshot_clamps_output_limit_and_budget_to_context_window() {
        let with_limit = |limit: Value| {
            let mut provider = snapshot("alpha");
            provider.model_metadata = Some(ModelMetadata {
                extensions: BTreeMap::from([("limit".into(), limit)]),
                ..Default::default()
            });
            provider
        };

        // 单目标自身 output > context（复现 kimi-k2.7-code 262000 / 262144）
        let oversized = with_limit(serde_json::json!({"context": 262_000, "output": 262_144}));
        assert_eq!(oversized.model_output_limit(), Some(262_000));
        assert_eq!(oversized.hard_output_limit(), Some(262_000));
        assert_eq!(oversized.output_budget(Some(262_144)), 262_000);
        assert_eq!(oversized.output_budget(Some(100_000)), 100_000);
        assert_eq!(oversized.output_budget(None), 262_000);

        // 仅登记 context 而未登记 output 时，显式与默认预算以及硬上限均不超过 context
        let context_only = with_limit(serde_json::json!({"context": 8_192}));
        assert_eq!(context_only.model_output_limit(), None);
        assert_eq!(context_only.hard_output_limit(), Some(8_192));
        assert_eq!(context_only.output_budget(Some(64_000)), 8_192);
        assert_eq!(context_only.output_budget(Some(4_096)), 4_096);
        assert_eq!(context_only.output_budget(None), 8_192);

        // 缺 context 时保留已知 output
        let output_only = with_limit(serde_json::json!({"output": 128_000}));
        assert_eq!(output_only.model_output_limit(), Some(128_000));
        assert_eq!(output_only.hard_output_limit(), Some(128_000));
        assert_eq!(output_only.output_budget(Some(200_000)), 128_000);
        assert_eq!(output_only.output_budget(None), 128_000);

        // context > u32::MAX 时不截断或溢出；无 output 时 hard_output_limit 饱和到 u32::MAX
        let huge_ctx = with_limit(serde_json::json!({
            "context": u64::from(u32::MAX) + 1024,
            "output": 262_144
        }));
        assert_eq!(huge_ctx.model_output_limit(), Some(262_144));
        assert_eq!(huge_ctx.hard_output_limit(), Some(262_144));
        assert_eq!(huge_ctx.output_budget(Some(300_000)), 262_144);

        let huge_ctx_only = with_limit(serde_json::json!({
            "context": u64::from(u32::MAX) + 1024
        }));
        assert_eq!(huge_ctx_only.model_output_limit(), None);
        assert_eq!(huge_ctx_only.hard_output_limit(), Some(u32::MAX));

        // 均未登记时无硬上限
        let empty = with_limit(serde_json::json!({}));
        assert_eq!(empty.hard_output_limit(), None);
    }
}
