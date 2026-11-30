//! Shared OpenAI-compatible thinking controls and model decoration forwarded
//! to `stravia:platform/helpers`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_sdk::{DiscoveredModel, PluginError, ProviderSnapshot};

use crate::ensure_native_platform;

pub fn supports_all_models(vendor_id: &str) -> bool {
    ensure_native_platform();
    stravia_vendor_sdk::platform::vendor_thinking_supports_all_models(vendor_id)
}

pub fn apply(
    vendor_id: &str,
    provider: &ProviderSnapshot,
    protocol: &str,
    request: &mut AiRequest,
) -> Result<(), PluginError> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::apply_vendor_thinking(vendor_id, provider, protocol, request)
}

pub fn decorate_discovered_model(vendor_id: &str, model: &mut DiscoveredModel) {
    ensure_native_platform();
    let _ = stravia_vendor_sdk::platform::decorate_discovered_model(vendor_id, model);
}

pub fn source_metadata(object: &Map<String, Value>) -> BTreeMap<String, Value> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::normalize_source_metadata(object).unwrap_or_default()
}
