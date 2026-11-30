//! Gemini imported tool-history helpers forwarded to `stravia:platform/helpers`.

use serde_json::Value;

use crate::ensure_native_platform;

pub fn supports_imported_tool_history(model: &str) -> bool {
    ensure_native_platform();
    stravia_vendor_sdk::platform::gemini_supports_imported_tool_history(model)
}

pub fn prepare_imported_tool_history(body: &mut Value) {
    ensure_native_platform();
    let _ = stravia_vendor_sdk::platform::gemini_prepare_imported_tool_history(body);
}
