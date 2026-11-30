//! Account identity display helpers forwarded to `stravia:platform/helpers`.

use crate::ensure_native_platform;

/// Returns the first non-empty trimmed account label candidate.
pub fn first_account_label<'a>(
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    ensure_native_platform();
    stravia_vendor_sdk::platform::first_account_label(candidates)
}
