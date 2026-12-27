use super::{PreparedVendorExecution, VendorRequest};

const VENDOR: &str = "command-code";

pub(super) fn response_category(vendor: &str, code: Option<&str>) -> Option<&'static str> {
    if vendor != VENDOR {
        return None;
    }
    match code {
        Some("model_not_found" | "invalid_model") => Some("model"),
        Some("authentication_error" | "invalid_api_key" | "unauthorized") => Some("authentication"),
        Some("permission_denied" | "forbidden") => Some("permission"),
        Some("quota_exceeded" | "insufficient_quota") => Some("quota"),
        Some("invalid_token" | "token_validation_error") => Some("token_validation"),
        Some("session_expired" | "invalid_session") => Some("session"),
        Some("unsupported" | "unsupported_operation") => Some("unsupported"),
        _ => None,
    }
}

pub(super) fn selected_model(
    prepared: &PreparedVendorExecution,
    request: &VendorRequest,
) -> Option<String> {
    if prepared.vendor_id == VENDOR && matches!(request, VendorRequest::Discover(_)) {
        prepared
            .provider
            .model
            .clone()
            .filter(|model| !model.trim().is_empty())
    } else {
        None
    }
}

#[test]
fn response_facts_are_closed_and_exact() {
    let command = super::ResponseFacts::from_bytes(
        VENDOR,
        None,
        br#"{"error":{"code":"model_not_found"}}"#,
        false,
    );
    assert_eq!(command.category, "model");
}
