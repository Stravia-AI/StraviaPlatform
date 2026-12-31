//! Host-native platform implementation backing Stravia's `stravia:codec@1.0.0`
//! and `stravia:platform@2.0.0` WIT interfaces.

pub mod account;
pub mod anthropic_thinking;
pub mod codec;
mod declarations;
pub mod errors;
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
use stravia_vendor_sdk::{PluginError, ProviderSnapshot};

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

    fn endpoint_url(&self, base_url: &str, path: &str) -> Result<String, PluginError> {
        urls::endpoint_url(base_url, path)
    }

    fn model_discovery_url(&self, base_url: &str) -> Result<String, PluginError> {
        urls::model_discovery_url(base_url)
    }

    fn apply_anthropic_egress_metadata(
        &self,
        provider: &ProviderSnapshot,
        request: &mut AiRequest,
    ) -> Result<(), PluginError> {
        anthropic_thinking::apply_anthropic_egress_metadata(provider, request);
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
