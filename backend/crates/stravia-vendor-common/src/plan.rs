//! Subscription plan formatting forwarded to `stravia:platform/helpers`.

use crate::ensure_native_platform;

/// Formats a raw upstream plan identifier into a human-readable display name.
pub fn display_name(raw: &str) -> Option<String> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::format_plan_display_name(raw)
}
