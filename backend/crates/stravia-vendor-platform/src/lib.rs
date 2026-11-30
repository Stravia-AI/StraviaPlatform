//! Host-native platform implementation backing Stravia's `stravia:codec@1.0.0`
//! and `stravia:platform@1.0.0` WIT interfaces.
//!
//! Upgrading this crate or `stravia-protocol-codec` upgrades all installed Wasm
//! vendor plugins automatically when the Stravia host is updated — no plugin
//! rebuild or republish is needed.

pub mod account;
pub mod anthropic_thinking;
pub mod catalog;
pub mod codec;
pub mod errors;
pub mod gemini;
pub mod plan;
pub mod thinking;
pub mod urls;

use std::collections::BTreeMap;
use std::sync::Once;

use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_sdk::net::Fields;
use stravia_vendor_sdk::platform::{
    AnthropicThinkingMathRequest, AnthropicThinkingProfile, EvaluateAnthropicThinkingInput,
    NativePlatformBackend, NormalizeAnthropicThinkingInput,
};
use stravia_vendor_sdk::{DiscoveredModel, PluginError, ProviderSnapshot};

struct HostPlatformBackend;

impl NativePlatformBackend for HostPlatformBackend {
    fn classify_upstream_error(&self, status: u16, headers: &Fields, body: &[u8]) -> PluginError {
        errors::upstream_error(status, headers, body)
    }

    fn classify_oauth_token_error(
        &self,
        status: u16,
        headers: &Fields,
        body: &[u8],
    ) -> PluginError {
        errors::oauth_token_error(status, headers, body)
    }

    fn classify_anthropic_error(
        &self,
        value: &Value,
        saw_response_event: bool,
    ) -> Option<PluginError> {
        errors::classify_anthropic_error(value, saw_response_event)
    }

    fn is_anthropic_protected_reasoning_message(&self, message: &str) -> bool {
        errors::anthropic_protected_reasoning_message(message)
    }

    fn endpoint_url(&self, base_url: &str, path: &str) -> Result<String, PluginError> {
        urls::endpoint_url(base_url, path)
    }

    fn model_discovery_url(&self, base_url: &str) -> Result<String, PluginError> {
        urls::model_discovery_url(base_url)
    }

    fn apply_vendor_thinking(
        &self,
        vendor_id: &str,
        provider: &ProviderSnapshot,
        protocol: &str,
        request: &mut AiRequest,
    ) -> Result<(), PluginError> {
        thinking::apply(vendor_id, provider, protocol, request)
    }

    fn apply_anthropic_egress_metadata(
        &self,
        provider: &ProviderSnapshot,
        request: &mut AiRequest,
    ) -> Result<(), PluginError> {
        anthropic_thinking::apply_anthropic_egress_metadata(provider, request);
        Ok(())
    }

    fn vendor_thinking_supports_all_models(&self, vendor_id: &str) -> bool {
        thinking::supports_all_models(vendor_id)
    }

    fn decorate_discovered_model(
        &self,
        vendor_id: &str,
        model: &mut DiscoveredModel,
    ) -> Result<(), PluginError> {
        thinking::decorate_discovered_model(vendor_id, model);
        Ok(())
    }

    fn normalize_source_metadata(
        &self,
        object: &Map<String, Value>,
    ) -> Result<BTreeMap<String, Value>, PluginError> {
        Ok(thinking::source_metadata(object))
    }

    fn evaluate_anthropic_thinking(
        &self,
        input: &EvaluateAnthropicThinkingInput,
    ) -> Result<AnthropicThinkingProfile, PluginError> {
        anthropic_thinking::evaluate_anthropic_thinking(input)
    }

    fn normalize_anthropic_thinking(
        &self,
        input: &NormalizeAnthropicThinkingInput,
    ) -> Result<Value, PluginError> {
        anthropic_thinking::normalize_anthropic_thinking(input)
    }

    fn anthropic_thinking_math(
        &self,
        input: &AnthropicThinkingMathRequest,
    ) -> Result<Value, PluginError> {
        anthropic_thinking::anthropic_thinking_math(input)
    }

    fn gemini_supports_imported_tool_history(&self, model: &str) -> bool {
        gemini::supports_imported_tool_history(model)
    }

    fn gemini_prepare_imported_tool_history(&self, body: &mut Value) -> Result<(), PluginError> {
        gemini::prepare_imported_tool_history(body);
        Ok(())
    }

    fn catalog_adapter_id_for_package(&self, npm_package: &str) -> Option<String> {
        catalog::adapter_id_for_package(npm_package).map(str::to_owned)
    }

    fn format_plan_display_name(&self, raw: &str) -> Option<String> {
        plan::display_name(raw)
    }

    fn first_account_label(&self, candidates: &[Option<String>]) -> Option<String> {
        account::first_account_label(candidates.iter().map(Option::as_deref))
    }
}

static CODEC_BACKEND: codec::HostCodecBackend = codec::HostCodecBackend;
static PLATFORM_BACKEND: HostPlatformBackend = HostPlatformBackend;
static REGISTERED: Once = Once::new();

/// Register host-native codec and platform implementations for native (non-wasm32)
/// calls through `stravia-vendor-sdk` (used by native plugin unit tests).
pub fn ensure_native_registered() {
    REGISTERED.call_once(|| {
        stravia_vendor_sdk::codec::register_native_codec_backend(&CODEC_BACKEND);
        stravia_vendor_sdk::platform::register_native_platform_backend(&PLATFORM_BACKEND);
    });
}
