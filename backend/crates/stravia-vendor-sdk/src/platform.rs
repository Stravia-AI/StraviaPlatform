//! Host-native shared platform helpers.
//!
//! On `wasm32`, timeless vendor-agnostic helpers invoke `stravia:platform/helpers@2.0.0`
//! and optional vendor/model-era compatibility helpers invoke
//! `stravia:platform/anthropic-thinking@2.0.0`. On native targets (unit tests), calls
//! dispatch to a registered [`NativePlatformBackend`] supplied by
//! `stravia-vendor-platform`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::AiRequest;

use crate::guest::{PluginError, ProviderSnapshot};
use crate::net::Fields;

#[cfg(target_arch = "wasm32")]
mod bindings {
    wit_bindgen::generate!({
        world: "platform-imports",
        path: "wit",
        generate_all,
    });
}

// 直接取生成 world 的元数据，保持 WIT 为唯一来源；由最终 guest 在编译期嵌入。
#[cfg(target_arch = "wasm32")]
pub(crate) const IMPORT_COMPONENT_TYPE: [u8; bindings::__WIT_BINDGEN_COMPONENT_TYPE.len()] =
    bindings::__WIT_BINDGEN_COMPONENT_TYPE;

fn default_true() -> bool {
    true
}

/// Shared Anthropic thinking capabilities view returned by host evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicThinkingCapabilities {
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub adaptive: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub efforts: Option<Vec<String>>,
}

/// Host evaluation of an Anthropic model's thinking capabilities and profile rules.
///
/// Every field carries `#[serde(default)]` so host upgrades adding or deprecating
/// rule metadata remain deserialization-compatible with older compiled plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicThinkingProfile {
    #[serde(default)]
    pub capabilities: AnthropicThinkingCapabilities,
    #[serde(default)]
    pub known_family: Option<String>,
    #[serde(default)]
    pub known_revision: Option<[u8; 3]>,
    #[serde(default)]
    pub is_recognized: bool,
    #[serde(default)]
    pub accepts_prefill: bool,
    #[serde(default)]
    pub adaptive_only: bool,
    #[serde(default)]
    pub supports_adaptive: bool,
    #[serde(default)]
    pub adaptive_by_default: bool,
    #[serde(default)]
    pub always_on: bool,
    #[serde(default)]
    pub between_tools: bool,
    #[serde(default)]
    pub disabled_requires_effort_cap: bool,
    #[serde(default)]
    pub forced_tool_use: bool,
    #[serde(default)]
    pub supports_message_threads: bool,
    #[serde(default)]
    pub has_known_effort_constraints: bool,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub discovery_efforts: Vec<String>,
}

/// Input payload for `evaluate-anthropic-thinking`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluateAnthropicThinkingInput {
    pub model_id: String,
    #[serde(default)]
    pub raw_capabilities: Option<Value>,
    #[serde(default)]
    pub declared_efforts: Option<Vec<String>>,
    #[serde(default)]
    pub capabilities_override: Option<AnthropicThinkingCapabilities>,
}

/// Input payload for atomic host-side `normalize-anthropic-thinking`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizeAnthropicThinkingInput {
    pub body: Value,
    #[serde(default)]
    pub capabilities_override: Option<AnthropicThinkingCapabilities>,
    #[serde(default)]
    pub auto_output_limit: bool,
    #[serde(default)]
    pub hard_output_limit: Option<u32>,
    #[serde(default = "default_true")]
    pub allow_default_effort: bool,
    #[serde(default)]
    pub explicit_off: bool,
}

/// Request variants for `anthropic-thinking-math`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AnthropicThinkingMathRequest {
    ClampEffort {
        model_id: String,
        capabilities: AnthropicThinkingCapabilities,
        requested: String,
    },
    ResolveEffort {
        model_id: String,
        capabilities: AnthropicThinkingCapabilities,
        requested: String,
    },
    StaticBudget {
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fallback_level: Option<String>,
    },
    RaiseExplicitMaxTokens {
        current: u32,
        budget: u32,
    },
    FitBudgetWithinAutoLimit {
        limit: u32,
        budget: u32,
    },
    CapEffortAtHigh {
        effort: String,
    },
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::*;
    use crate::guest::{ErrorKind, UpstreamFailure};
    use bindings::stravia::platform::{anthropic_thinking, helpers};

    fn to_wit_headers(headers: &Fields) -> Vec<helpers::HeaderField> {
        headers
            .iter()
            .map(|f| helpers::HeaderField {
                name: f.name.clone(),
                value: f.bytes.clone(),
            })
            .collect()
    }

    fn map_err(err: helpers::PlatformError) -> PluginError {
        let kind = match err.code.as_str() {
            "unsupported" => ErrorKind::Unsupported,
            "invalid" => ErrorKind::Invalid,
            "invalid-response" => ErrorKind::InvalidResponse,
            "auth" => ErrorKind::Auth,
            "continuation-not-found" => ErrorKind::ContinuationNotFound,
            "continuation-unavailable" => ErrorKind::ContinuationUnavailable,
            "protected-reasoning-rejected" => ErrorKind::ProtectedReasoningRejected,
            "resource-exhausted" => ErrorKind::ResourceExhausted,
            "provider-not-found" => ErrorKind::ProviderNotFound,
            "upstream" => ErrorKind::Upstream(UpstreamFailure {
                model_error_kind: err
                    .model_error_kind
                    .as_deref()
                    .map(crate::codec::parse_model_error_kind),
                retry_after_milliseconds: err.retry_after_millis,
                transport_failure: err.transport_failure,
            }),
            _ => ErrorKind::Trapped,
        };
        PluginError {
            kind,
            message: err.message,
            upstream_status: err.upstream_status,
        }
    }

    fn invalid(message: impl Into<String>) -> PluginError {
        PluginError {
            kind: ErrorKind::Invalid,
            message: message.into(),
            upstream_status: None,
        }
    }

    // ── stravia:platform/helpers@2.0.0 ───────────────────────────────────────

    pub fn classify_upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
        map_err(helpers::classify_upstream_error(
            status,
            &to_wit_headers(headers),
            body,
        ))
    }

    pub fn classify_oauth_token_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
        map_err(helpers::classify_oauth_token_error(
            status,
            &to_wit_headers(headers),
            body,
        ))
    }

    pub fn endpoint_url(base_url: &str, path: &str) -> Result<String, PluginError> {
        helpers::endpoint_url(base_url, path).map_err(map_err)
    }

    pub fn model_discovery_url(base_url: &str) -> Result<String, PluginError> {
        helpers::model_discovery_url(base_url).map_err(map_err)
    }

    pub fn normalize_source_metadata(
        object: &Map<String, Value>,
    ) -> Result<BTreeMap<String, Value>, PluginError> {
        let bytes = serde_json::to_vec(object)
            .map_err(|e| invalid(format!("failed to serialize source metadata: {e}")))?;
        let updated = helpers::normalize_source_metadata(&bytes).map_err(map_err)?;
        serde_json::from_slice(&updated)
            .map_err(|e| invalid(format!("invalid normalized metadata JSON: {e}")))
    }

    pub fn format_plan_display_name(raw: &str) -> Option<String> {
        helpers::format_plan_display_name(raw)
    }

    pub fn first_account_label<'a>(
        candidates: impl IntoIterator<Item = Option<&'a str>>,
    ) -> Option<String> {
        let list: Vec<Option<String>> = candidates
            .into_iter()
            .map(|c| c.map(str::to_owned))
            .collect();
        helpers::first_account_label(&list)
    }

    // ── stravia:platform/anthropic-thinking@2.0.0 ────────────────────────────

    pub fn apply_anthropic_egress_metadata(
        provider: &ProviderSnapshot,
        request: &mut AiRequest,
    ) -> Result<(), PluginError> {
        let provider_bytes = serde_json::to_vec(provider)
            .map_err(|e| invalid(format!("failed to serialize provider: {e}")))?;
        // 该 hostcall 只归一化参数、补充出站元数据，不读取历史。历史留在 guest，
        // 序列化失败也必须先还原原请求；只有完整解码成功后才提交新参数。
        let items = std::mem::take(&mut request.items);
        let req_bytes = stravia_protocol_contract::json::to_vec(request);
        request.items = items;
        let req_bytes =
            req_bytes.map_err(|e| invalid(format!("failed to serialize request: {e}")))?;
        let updated =
            anthropic_thinking::apply_anthropic_egress_metadata(&provider_bytes, &req_bytes)
                .map_err(map_err)?;
        let mut updated: AiRequest = serde_json::from_slice(&updated)
            .map_err(|e| invalid(format!("invalid updated request JSON: {e}")))?;
        updated.items = std::mem::take(&mut request.items);
        *request = updated;
        Ok(())
    }

    pub fn evaluate_anthropic_thinking(
        input: &EvaluateAnthropicThinkingInput,
    ) -> Result<AnthropicThinkingProfile, PluginError> {
        let bytes = serde_json::to_vec(input)
            .map_err(|e| invalid(format!("failed to serialize thinking input: {e}")))?;
        let result = anthropic_thinking::evaluate_anthropic_thinking(&bytes).map_err(map_err)?;
        serde_json::from_slice(&result)
            .map_err(|e| invalid(format!("invalid thinking profile JSON: {e}")))
    }

    pub fn normalize_anthropic_thinking(
        input: &NormalizeAnthropicThinkingInput,
    ) -> Result<Value, PluginError> {
        let bytes = stravia_protocol_contract::json::to_vec(input)
            .map_err(|e| invalid(format!("failed to serialize normalize input: {e}")))?;
        let result = anthropic_thinking::normalize_anthropic_thinking(&bytes).map_err(map_err)?;
        serde_json::from_slice(&result)
            .map_err(|e| invalid(format!("invalid normalized Anthropic body JSON: {e}")))
    }

    pub fn anthropic_thinking_math(
        input: &AnthropicThinkingMathRequest,
    ) -> Result<Value, PluginError> {
        let bytes = serde_json::to_vec(input)
            .map_err(|e| invalid(format!("failed to serialize thinking math input: {e}")))?;
        let result = anthropic_thinking::anthropic_thinking_math(&bytes).map_err(map_err)?;
        serde_json::from_slice(&result)
            .map_err(|e| invalid(format!("invalid thinking math result JSON: {e}")))
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::sync::OnceLock;

    use super::*;

    pub trait NativePlatformBackend: Send + Sync {
        fn classify_upstream_error(
            &self,
            status: u16,
            headers: &Fields,
            body: &[u8],
        ) -> PluginError;
        fn classify_oauth_token_error(
            &self,
            status: u16,
            headers: &Fields,
            body: &[u8],
        ) -> PluginError;
        fn endpoint_url(&self, base_url: &str, path: &str) -> Result<String, PluginError>;
        fn model_discovery_url(&self, base_url: &str) -> Result<String, PluginError>;
        fn apply_anthropic_egress_metadata(
            &self,
            provider: &ProviderSnapshot,
            request: &mut AiRequest,
        ) -> Result<(), PluginError>;
        fn normalize_source_metadata(
            &self,
            object: &Map<String, Value>,
        ) -> Result<BTreeMap<String, Value>, PluginError>;
        fn evaluate_anthropic_thinking(
            &self,
            input: &EvaluateAnthropicThinkingInput,
        ) -> Result<AnthropicThinkingProfile, PluginError>;
        fn normalize_anthropic_thinking(
            &self,
            input: &NormalizeAnthropicThinkingInput,
        ) -> Result<Value, PluginError>;
        fn anthropic_thinking_math(
            &self,
            input: &AnthropicThinkingMathRequest,
        ) -> Result<Value, PluginError>;
        fn format_plan_display_name(&self, raw: &str) -> Option<String>;
        fn first_account_label(&self, candidates: &[Option<String>]) -> Option<String>;
    }

    static BACKEND: OnceLock<&'static dyn NativePlatformBackend> = OnceLock::new();

    pub fn register_native_platform_backend(backend: &'static dyn NativePlatformBackend) {
        let _ = BACKEND.set(backend);
    }

    fn backend() -> &'static dyn NativePlatformBackend {
        *BACKEND.get().expect(
            "stravia-vendor-sdk native platform backend not registered; \
             call via stravia_vendor_common or register stravia_vendor_platform in native tests",
        )
    }

    pub fn classify_upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
        backend().classify_upstream_error(status, headers, body)
    }

    pub fn classify_oauth_token_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
        backend().classify_oauth_token_error(status, headers, body)
    }

    pub fn endpoint_url(base_url: &str, path: &str) -> Result<String, PluginError> {
        backend().endpoint_url(base_url, path)
    }

    pub fn model_discovery_url(base_url: &str) -> Result<String, PluginError> {
        backend().model_discovery_url(base_url)
    }

    pub fn apply_anthropic_egress_metadata(
        provider: &ProviderSnapshot,
        request: &mut AiRequest,
    ) -> Result<(), PluginError> {
        backend().apply_anthropic_egress_metadata(provider, request)
    }

    pub fn normalize_source_metadata(
        object: &Map<String, Value>,
    ) -> Result<BTreeMap<String, Value>, PluginError> {
        backend().normalize_source_metadata(object)
    }

    pub fn evaluate_anthropic_thinking(
        input: &EvaluateAnthropicThinkingInput,
    ) -> Result<AnthropicThinkingProfile, PluginError> {
        backend().evaluate_anthropic_thinking(input)
    }

    pub fn normalize_anthropic_thinking(
        input: &NormalizeAnthropicThinkingInput,
    ) -> Result<Value, PluginError> {
        backend().normalize_anthropic_thinking(input)
    }

    pub fn anthropic_thinking_math(
        input: &AnthropicThinkingMathRequest,
    ) -> Result<Value, PluginError> {
        backend().anthropic_thinking_math(input)
    }

    pub fn format_plan_display_name(raw: &str) -> Option<String> {
        backend().format_plan_display_name(raw)
    }

    pub fn first_account_label<'a>(
        candidates: impl IntoIterator<Item = Option<&'a str>>,
    ) -> Option<String> {
        let list: Vec<Option<String>> = candidates
            .into_iter()
            .map(|c| c.map(str::to_owned))
            .collect();
        backend().first_account_label(&list)
    }
}

pub use imp::*;

/// Convenience helpers built atop [`anthropic_thinking_math`].
pub fn clamp_anthropic_effort(
    model_id: &str,
    capabilities: &AnthropicThinkingCapabilities,
    requested: &str,
) -> Option<String> {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::ClampEffort {
        model_id: model_id.to_owned(),
        capabilities: capabilities.clone(),
        requested: requested.to_owned(),
    })
    .ok()
    .and_then(|v| v.as_str().map(str::to_owned))
}

pub fn resolve_anthropic_effort(
    model_id: &str,
    capabilities: &AnthropicThinkingCapabilities,
    requested: &str,
) -> Option<String> {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::ResolveEffort {
        model_id: model_id.to_owned(),
        capabilities: capabilities.clone(),
        requested: requested.to_owned(),
    })
    .ok()
    .and_then(|v| v.as_str().map(str::to_owned))
}

pub fn static_budget_for_effort(
    effort: Option<&str>,
    fallback: Option<stravia_protocol_contract::thinking::ThinkingLevel>,
) -> u32 {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::StaticBudget {
        effort: effort.map(str::to_owned),
        fallback_level: fallback.map(|level| level.as_str().to_owned()),
    })
    .ok()
    .and_then(|v| v.as_u64())
    .and_then(|v| u32::try_from(v).ok())
    .unwrap_or(1024)
}

pub fn raise_explicit_max_tokens(current: u32, budget: u32) -> u32 {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::RaiseExplicitMaxTokens {
        current,
        budget,
    })
    .ok()
    .and_then(|v| v.as_u64())
    .and_then(|v| u32::try_from(v).ok())
    .unwrap_or(current)
}

pub fn fit_budget_within_auto_limit(limit: u32, budget: u32) -> Option<u32> {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::FitBudgetWithinAutoLimit {
        limit,
        budget,
    })
    .ok()
    .and_then(|v| v.as_u64())
    .and_then(|v| u32::try_from(v).ok())
}

pub fn cap_anthropic_effort_at_high(effort: &str) -> String {
    anthropic_thinking_math(&AnthropicThinkingMathRequest::CapEffortAtHigh {
        effort: effort.to_owned(),
    })
    .ok()
    .and_then(|v| v.as_str().map(str::to_owned))
    .unwrap_or_else(|| effort.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_thinking_profile_deserializes_from_partial_or_extended_json() {
        let empty: AnthropicThinkingProfile =
            serde_json::from_str("{}").expect("empty profile JSON must default cleanly");
        assert!(!empty.is_recognized);
        assert!(empty.discovery_efforts.is_empty());

        let extended: AnthropicThinkingProfile = serde_json::from_str(
            r#"{"is_recognized":true,"future_host_flag":42,"capabilities":{"thinking":true,"future_cap":true}}"#,
        )
        .expect("unknown future fields must be ignored cleanly");
        assert!(extended.is_recognized);
        assert_eq!(extended.capabilities.thinking, Some(true));
    }
}
