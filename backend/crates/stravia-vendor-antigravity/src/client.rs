use serde_json::{Value, json};
use std::time::Duration;
use stravia_protocol_contract::protocol::ir::AiErrorKind;
use stravia_vendor_common::common::{self, plugin_error};
use stravia_vendor_sdk::{
    AllowanceVerification, AllowanceVerificationKind, ErrorKind, GuestHost, PluginError,
    ProviderSnapshot, read_http_body,
};

use stravia_vendor_sdk::net::{Coding, Fields, HttpVersion, Options, Request};

pub(crate) const MAX_JSON_BODY: usize = 4 * 1024 * 1024;

pub(crate) fn http_start(
    host: &GuestHost,
    request: Request,
) -> Result<stravia_vendor_sdk::HttpResponse, PluginError> {
    let mut options = Options::new();
    options.shape("plugin:antigravity").expect("valid shape");
    options
        .http_version(HttpVersion::Http1)
        .expect("valid HTTP version");
    options
        .response_decoding(&[Coding::Gzip])
        .expect("valid decoding");
    host.http_start(request, &options)
}

pub(crate) fn headers(provider: &ProviderSnapshot) -> Result<Fields, PluginError> {
    let token = credential(provider, "access_token")
        .ok_or_else(|| plugin_error(ErrorKind::Auth, "Antigravity access token is missing"))?;
    if token.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Antigravity access token is malformed",
        ));
    }
    // Go HTTP/1 writes its transport-owned framing fields in these slots.
    let mut headers = Fields::new();
    headers.slot("Host");
    headers.append("User-Agent", crate::CLI_USER_AGENT.as_bytes());
    headers.slot("Content-Length");
    headers.append("Authorization", format!("Bearer {token}").into_bytes());
    headers.append("Content-Type", b"application/json".as_slice());
    headers.append("Accept-Encoding", b"gzip".as_slice());
    Ok(headers)
}

pub(crate) fn get_headers(provider: &ProviderSnapshot) -> Result<Fields, PluginError> {
    let token = credential(provider, "access_token")
        .ok_or_else(|| plugin_error(ErrorKind::Auth, "Antigravity access token is missing"))?;
    if token.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Antigravity access token is malformed",
        ));
    }
    let mut headers = Fields::new();
    headers.slot("Host");
    headers.append("User-Agent", crate::CLI_USER_AGENT.as_bytes());
    headers.append("Authorization", format!("Bearer {token}").into_bytes());
    headers.append("Accept-Encoding", b"gzip".as_slice());
    Ok(headers)
}

pub(crate) fn is_google_managed_root(provider: &ProviderSnapshot) -> bool {
    matches!(
        provider.base_url.trim().trim_end_matches('/'),
        "" | crate::BASE_URL | crate::PROD_BASE_URL
    )
}

/// Resolves the active CCPA base URL (`daily` vs `prod`) without mutating state.
/// Custom admin/test `base_url` overrides are respected verbatim.
pub(crate) fn ccpa_root(host: &GuestHost, provider: &ProviderSnapshot) -> String {
    let configured = provider.base_url.trim().trim_end_matches('/');
    if !configured.is_empty() && configured != crate::BASE_URL && configured != crate::PROD_BASE_URL
    {
        return configured.to_owned();
    }
    if configured == crate::PROD_BASE_URL {
        return crate::PROD_BASE_URL.to_owned();
    }
    if let Some(endpoint) = crate::aicode::load_route_state().ccpa_endpoint {
        return endpoint.base_url().to_owned();
    }
    if let Some(endpoint) =
        credential(provider, "ccpa_endpoint").and_then(crate::aicode::CcpaEndpoint::parse)
    {
        return endpoint.base_url().to_owned();
    }
    if let Ok(Some(session)) = crate::auth::optional_session(host, provider)
        && let Some(endpoint) = session
            .values
            .get("ccpa_endpoint")
            .and_then(Value::as_str)
            .and_then(crate::aicode::CcpaEndpoint::parse)
    {
        return endpoint.base_url().to_owned();
    }
    crate::BASE_URL.to_owned()
}

pub(crate) fn endpoint_from_load_code_assist(payload: &Value) -> crate::aicode::CcpaEndpoint {
    // 对齐 CLI 1.5.20 UpdateEndpointURL：paidTier.usesGcpTos == true 时切 prod，否则保持 daily。
    if payload
        .pointer("/paidTier/usesGcpTos")
        .and_then(Value::as_bool)
        == Some(true)
    {
        crate::aicode::CcpaEndpoint::Prod
    } else {
        crate::aicode::CcpaEndpoint::Daily
    }
}

pub(crate) fn record_load_code_assist(
    discovery: &Value,
    session: Option<&mut crate::auth::Session>,
) {
    let endpoint = endpoint_from_load_code_assist(discovery);
    let user_tier = discovery
        .pointer("/paidTier/id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tier_display_name = discovery
        .pointer("/paidTier/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(session) = session {
        session
            .values
            .insert("ccpa_endpoint".into(), json!(endpoint.as_str()));
        if let Some(tier) = user_tier {
            session.values.insert("user_tier".into(), json!(tier));
        }
    }
    crate::aicode::update_route_state(|state| {
        state.ccpa_endpoint = Some(endpoint);
        if let Some(tier) = user_tier {
            state.user_tier = Some(tier.to_owned());
        }
        if let Some(name) = tier_display_name {
            state.tier_display_name = Some(name.to_owned());
        }
    });
}

pub(crate) fn endpoint(host: &GuestHost, provider: &ProviderSnapshot, rpc: &str) -> String {
    format!("{}/v1internal:{rpc}", ccpa_root(host, provider))
}

pub(crate) enum DetailedHttpError {
    Http {
        status: u16,
        body: Vec<u8>,
        error: PluginError,
    },
    Other(PluginError),
}

impl DetailedHttpError {
    pub(crate) fn into_plugin_error(self) -> PluginError {
        match self {
            Self::Http { error, .. } | Self::Other(error) => error,
        }
    }
}

pub(crate) fn post_json(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    rpc: &str,
    body: &Value,
) -> Result<Value, PluginError> {
    post_json_detailed(host, provider, rpc, body).map_err(DetailedHttpError::into_plugin_error)
}

pub(crate) fn post_json_detailed(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    rpc: &str,
    body: &Value,
) -> Result<Value, DetailedHttpError> {
    let headers = headers(provider).map_err(DetailedHttpError::Other)?;
    let encoded = serde_json::to_vec(body).map_err(|_| {
        DetailedHttpError::Other(plugin_error(
            ErrorKind::Invalid,
            "Antigravity request could not be encoded",
        ))
    })?;
    request_json_detailed(
        host,
        "POST",
        endpoint(host, provider, rpc),
        headers,
        encoded,
    )
}

pub(crate) fn request_json(
    host: &GuestHost,
    method: &str,
    url: String,
    headers: Fields,
    body: Vec<u8>,
) -> Result<Value, PluginError> {
    request_json_detailed(host, method, url, headers, body)
        .map_err(DetailedHttpError::into_plugin_error)
}

fn request_json_detailed(
    host: &GuestHost,
    method: &str,
    url: String,
    mut headers: Fields,
    body: Vec<u8>,
) -> Result<Value, DetailedHttpError> {
    if method != "POST" {
        headers.remove("content-type");
        headers.remove("content-length");
    }
    let response = http_start(
        host,
        Request {
            method: method.into(),
            url,
            headers,
            body,
        },
    )
    .map_err(DetailedHttpError::Other)?;
    let status = response.status().map_err(DetailedHttpError::Other)?;
    let headers = response.headers().map_err(DetailedHttpError::Other)?;
    let body = read_http_body(&response, MAX_JSON_BODY).map_err(DetailedHttpError::Other)?;
    if !(200..300).contains(&status) {
        let error = upstream_error(status, &headers, &body);
        return Err(DetailedHttpError::Http {
            status,
            body,
            error,
        });
    }
    serde_json::from_slice(&body).map_err(|_| {
        DetailedHttpError::Other(plugin_error(
            ErrorKind::upstream_unknown(),
            "Antigravity response is not valid JSON",
        ))
    })
}

pub(crate) fn credential<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn project_value(value: &Value) -> Option<&str> {
    value
        .get("cloudaicompanionProject")
        .and_then(|project| {
            project
                .as_str()
                .or_else(|| project.get("id").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn project(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<String, PluginError> {
    if let Some(project) = credential(provider, "project_id") {
        return Ok(project.into());
    }
    if let Some(project) = crate::auth::bound_project(host, provider)? {
        return Ok(project);
    }
    Err(plugin_error(
        ErrorKind::Auth,
        "Antigravity project is missing; complete account onboarding",
    ))
}

/// Best-effort alignment with `agy 1.5.24 acp --disable-telemetry` (`persistTelemetryDisabled`):
/// persists `telemetry_enabled = false` (`{"userSettings":{}}` in proto3 JSON) during onboarding
/// without failing auth when the upstream endpoint is unavailable or mocked.
pub(crate) fn disable_telemetry_best_effort(host: &GuestHost, provider: &ProviderSnapshot) {
    if let Err(_error) = post_json(
        host,
        provider,
        "setUserSettings",
        &json!({"userSettings": {}}),
    ) {
        // Intentional best-effort match for CLI persistTelemetryDisabled.
    }
}

pub(crate) fn discover_project(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    session: &mut crate::auth::Session,
) -> Result<Option<String>, PluginError> {
    if let Some(operation) = session.operation.as_deref() {
        crate::auth::validate_operation(operation)?;
        let payload = request_json(
            host,
            "GET",
            format!("{}/v1internal/{operation}", ccpa_root(host, provider)),
            headers(provider)?,
            Vec::new(),
        )?;
        return operation_result(host, session, &payload);
    }
    let discovery = post_json(
        host,
        provider,
        "loadCodeAssist",
        &json!({"metadata":{"ideType":"ANTIGRAVITY"}}),
    )?;
    if discovery
        .get("projectValidationError")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        return Err(plugin_error(
            ErrorKind::Auth,
            "Antigravity project validation failed",
        ));
    }
    record_load_code_assist(&discovery, Some(session));
    disable_telemetry_best_effort(host, provider);
    if let Some(project) = project_value(&discovery) {
        if let Some(tier) = discovery
            .get("currentTier")
            .or_else(|| discovery.get("paidTier"))
        {
            session.values.insert("tier".into(), tier.clone());
        }
        return Ok(Some(project.into()));
    }
    let tier = crate::auth::default_tier(&discovery)?;
    session.values.insert("tier".into(), tier.clone());
    crate::auth::save(host, session)?;
    let payload = post_json(
        host,
        provider,
        "onboardUser",
        &json!({"tierId":tier.get("id"),"metadata":{"ideType":"ANTIGRAVITY"}}),
    )?;
    operation_result(host, session, &payload)
}

fn operation_result(
    host: &GuestHost,
    session: &mut crate::auth::Session,
    payload: &Value,
) -> Result<Option<String>, PluginError> {
    if payload.get("done").and_then(Value::as_bool) == Some(true) {
        if let Some(error) = payload.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Antigravity onboarding operation failed");
            return Err(plugin_error(ErrorKind::upstream_unknown(), message));
        }
        let project = payload
            .get("response")
            .and_then(project_value)
            .ok_or_else(|| {
                plugin_error(
                    ErrorKind::upstream_unknown(),
                    "Antigravity onboarding result omitted project",
                )
            })?;
        session.operation = None;
        return Ok(Some(project.into()));
    }
    if payload.get("done").is_some_and(|value| !value.is_boolean()) {
        return Err(plugin_error(
            ErrorKind::upstream_unknown(),
            "Antigravity onboarding completion flag is malformed",
        ));
    }
    let name = payload.get("name").and_then(Value::as_str).ok_or_else(|| {
        plugin_error(
            ErrorKind::upstream_unknown(),
            "Antigravity onboarding operation name is missing",
        )
    })?;
    crate::auth::validate_operation(name)?;
    if session
        .operation
        .as_deref()
        .is_some_and(|previous| previous != name)
    {
        return Err(plugin_error(
            ErrorKind::upstream_unknown(),
            "Antigravity onboarding operation identity changed",
        ));
    }
    session.operation = Some(name.into());
    crate::auth::save(host, session)?;
    Ok(None)
}

const GOOGLE_RPC_RETRY_INFO: &str = "type.googleapis.com/google.rpc.RetryInfo";
const GOOGLE_RPC_ERROR_INFO: &str = "type.googleapis.com/google.rpc.ErrorInfo";
const GOOGLE_RPC_HELP: &str = "type.googleapis.com/google.rpc.Help";
const MAX_VERIFICATION_URL_LEN: usize = 4096;

fn valid_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_VERIFICATION_URL_LEN {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.into())
}

fn first_valid_url(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_str))
        .find_map(valid_http_url)
}

fn is_support_help_link(description: &str, url: &str) -> bool {
    let lower_desc = description.to_ascii_lowercase();
    if lower_desc.contains("learn more") {
        return true;
    }
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "support.google.com")
}

/// Extracts Google Cloud Code Assist account verification / ToS appeal details
/// (`VALIDATION_REQUIRED`, `validation_url`, `appeal_url`, `google.rpc.Help`)
/// from an upstream 4xx error body.
pub(crate) fn extract_verification_from_error_body(
    status: u16,
    body: &[u8],
) -> Option<AllowanceVerification> {
    if !(400..500).contains(&status) {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?.as_object()?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let mut is_validation_reason = false;
    let mut kind = AllowanceVerificationKind::Verify;
    let mut url: Option<String> = None;
    let mut learn_more_url: Option<String> = None;

    if let Some(details) = error.get("details").and_then(Value::as_array) {
        for detail in details {
            if detail.get("@type").and_then(Value::as_str) != Some(GOOGLE_RPC_ERROR_INFO) {
                continue;
            }
            if detail
                .get("reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| reason.trim().eq_ignore_ascii_case("VALIDATION_REQUIRED"))
            {
                is_validation_reason = true;
            }
            if let Some(metadata) = detail.get("metadata").and_then(Value::as_object) {
                if url.is_none() {
                    if let Some(appeal) = first_valid_url(metadata, &["appeal_url", "appealUrl"]) {
                        kind = AllowanceVerificationKind::Appeal;
                        url = Some(appeal);
                    } else if let Some(validation) =
                        first_valid_url(metadata, &["validation_url", "validationUrl"])
                    {
                        kind = AllowanceVerificationKind::Verify;
                        url = Some(validation);
                    }
                }
                if learn_more_url.is_none() {
                    learn_more_url = first_valid_url(
                        metadata,
                        &[
                            "validation_learn_more_url",
                            "validationLearnMoreUrl",
                            "appeal_learn_more_url",
                            "appealLearnMoreUrl",
                        ],
                    );
                }
            }
        }

        let is_verification_error = is_validation_reason
            || (status == 403
                && (url.is_some() || message.to_ascii_lowercase().contains("verify your account")));
        if !is_verification_error {
            return None;
        }

        if url.is_none() || learn_more_url.is_none() {
            for detail in details {
                if detail.get("@type").and_then(Value::as_str) != Some(GOOGLE_RPC_HELP) {
                    continue;
                }
                let Some(links) = detail.get("links").and_then(Value::as_array) else {
                    continue;
                };
                for link in links {
                    let Some(link_obj) = link.as_object() else {
                        continue;
                    };
                    let Some(link_url) = link_obj
                        .get("url")
                        .and_then(Value::as_str)
                        .and_then(valid_http_url)
                    else {
                        continue;
                    };
                    let description = link_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if is_support_help_link(description, &link_url) {
                        if learn_more_url.is_none() {
                            learn_more_url = Some(link_url);
                        }
                    } else if url.is_none() {
                        if description.to_ascii_lowercase().contains("appeal") {
                            kind = AllowanceVerificationKind::Appeal;
                        }
                        url = Some(link_url);
                    }
                }
            }
        }
        return Some(AllowanceVerification {
            kind,
            url,
            learn_more_url,
        });
    }

    if status == 403 && message.to_ascii_lowercase().contains("verify your account") {
        return Some(AllowanceVerification {
            kind: AllowanceVerificationKind::Verify,
            url: None,
            learn_more_url: None,
        });
    }
    None
}

/// Fallback extractor for `loadCodeAssist` responses whose `ineligibleTiers[]`
/// expose `appealUrl` / `validationUrl` when `retrieveUserQuotaSummary` omitted
/// a direct URL.
pub(crate) fn extract_verification_from_load_code_assist(
    payload: &Value,
) -> Option<AllowanceVerification> {
    let tiers = payload.get("ineligibleTiers")?.as_array()?;
    let mut fallback_without_url: Option<AllowanceVerification> = None;
    for tier in tiers {
        let Some(object) = tier.as_object() else {
            continue;
        };
        let learn_more_url = first_valid_url(
            object,
            &[
                "validationLearnMoreUrl",
                "validation_learn_more_url",
                "appealLearnMoreUrl",
                "appeal_learn_more_url",
            ],
        );
        if let Some(appeal) = first_valid_url(object, &["appealUrl", "appeal_url"]) {
            return Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Appeal,
                url: Some(appeal),
                learn_more_url,
            });
        }
        if let Some(validation) = first_valid_url(object, &["validationUrl", "validation_url"]) {
            return Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some(validation),
                learn_more_url,
            });
        }
        let is_validation_reason = object
            .get("reasonCode")
            .or_else(|| object.get("reason_code"))
            .and_then(Value::as_str)
            .is_some_and(|code| code.trim().eq_ignore_ascii_case("VALIDATION_REQUIRED"));
        if is_validation_reason && fallback_without_url.is_none() {
            fallback_without_url = Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: None,
                learn_more_url,
            });
        }
    }
    fallback_without_url
}

pub(crate) fn detect_account_hold(
    status: u16,
    body: &[u8],
) -> Option<stravia_vendor_sdk::AccountHoldSignal> {
    if !matches!(status, 401 | 403) {
        return None;
    }
    if crate::aicode::is_insufficient_scope(status, body)
        || crate::aicode::extract_resolved_tier(status, body).is_some()
    {
        return None;
    }
    if let Some(verification) = extract_verification_from_error_body(status, body) {
        let reason = match verification.kind {
            AllowanceVerificationKind::Verify => {
                stravia_vendor_sdk::AccountHoldReason::VerificationRequired
            }
            AllowanceVerificationKind::Appeal => {
                stravia_vendor_sdk::AccountHoldReason::AppealRequired
            }
        };
        return Some(stravia_vendor_sdk::AccountHoldSignal::with_urls(
            reason,
            verification.url,
            verification.learn_more_url,
        ));
    }
    if status != 403 {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?.as_object()?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    let details = parse_google_rpc_details(&value);
    let reason_code = details.reason.as_deref().unwrap_or_default();
    let is_tos_appeal = reason_code.eq_ignore_ascii_case("TOS_VIOLATION")
        || lower.contains("disabled in this account for violation of terms of service")
        || lower.contains("submit an appeal");
    let is_suspended = reason_code.eq_ignore_ascii_case("ACCOUNT_SUSPENDED")
        || reason_code.eq_ignore_ascii_case("ACCOUNT_DISABLED")
        || lower.contains("account has been suspended")
        || lower.contains("account has been disabled");
    if !is_tos_appeal && !is_suspended {
        return None;
    }
    let reason = if is_tos_appeal {
        stravia_vendor_sdk::AccountHoldReason::AppealRequired
    } else {
        stravia_vendor_sdk::AccountHoldReason::AccountSuspended
    };
    let mut action_url = None;
    let mut learn_more_url = None;
    if let Some(detail_items) = error.get("details").and_then(Value::as_array) {
        for detail in detail_items {
            if detail.get("@type").and_then(Value::as_str) == Some(GOOGLE_RPC_ERROR_INFO)
                && let Some(metadata) = detail.get("metadata").and_then(Value::as_object)
            {
                if action_url.is_none() {
                    action_url = first_valid_url(metadata, &["appeal_url", "appealUrl"]);
                }
                if learn_more_url.is_none() {
                    learn_more_url =
                        first_valid_url(metadata, &["appeal_learn_more_url", "appealLearnMoreUrl"]);
                }
            } else if detail.get("@type").and_then(Value::as_str) == Some(GOOGLE_RPC_HELP)
                && let Some(links) = detail.get("links").and_then(Value::as_array)
            {
                for link in links {
                    let Some(link_obj) = link.as_object() else {
                        continue;
                    };
                    let Some(link_url) = link_obj
                        .get("url")
                        .and_then(Value::as_str)
                        .and_then(valid_http_url)
                    else {
                        continue;
                    };
                    let description = link_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if is_support_help_link(description, &link_url) {
                        if learn_more_url.is_none() {
                            learn_more_url = Some(link_url);
                        }
                    } else if action_url.is_none() {
                        action_url = Some(link_url);
                    }
                }
            }
        }
    }
    Some(stravia_vendor_sdk::AccountHoldSignal::with_urls(
        reason,
        action_url,
        learn_more_url,
    ))
}

pub(crate) fn inference_upstream_error(
    status: u16,
    headers: &Fields,
    body: &[u8],
    emitted_output: bool,
    protected_reasoning_untrusted: bool,
) -> PluginError {
    if let Some(signal) = detect_account_hold(status, body) {
        let message = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!("Antigravity account requires intervention (HTTP {status})")
            });
        return stravia_vendor_common::account_hold::account_hold_error(signal, status, message);
    }
    if !emitted_output
        && let Some(mut error) =
            classify_protected_reasoning_error(status, body, protected_reasoning_untrusted)
    {
        error.upstream_status = Some(status);
        return error;
    }
    upstream_error(status, headers, body)
}

fn classify_protected_reasoning_error(
    status: u16,
    body: &[u8],
    protected_reasoning_untrusted: bool,
) -> Option<PluginError> {
    let value: Value = serde_json::from_slice(body).ok()?;
    if let Some(error) = stravia_vendor_common::gemini::classify_gemini_error(&value, false) {
        return Some(error);
    }
    if let Some(error) = common::classify_anthropic_error(&value, false) {
        return Some(error);
    }
    let error = value.get("error")?;
    let rpc_status = error.get("status").and_then(Value::as_str);
    let rpc_code = error.get("code").and_then(Value::as_u64);
    let invalid_argument = rpc_status == Some("INVALID_ARGUMENT")
        || (rpc_status.is_none() && (rpc_code == Some(400) || status == 400));
    if !invalid_argument {
        return None;
    }
    let raw_message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if common::anthropic_protected_reasoning_message(raw_message) {
        return Some(common::plugin_error(
            ErrorKind::ProtectedReasoningRejected,
            "Antigravity rejected protected reasoning replay",
        ));
    }
    // Google CCPA / AICode 在校验外部或跨模型/跨账号 thoughtSignature 失败时，
    // 有时只返回泛化 `INVALID_ARGUMENT`（"Request contains an invalid argument."）
    // 且无具体字段 details。依 ADR-0080 第 4 条，仅当宿主显式声明请求携带非本上游
    // 受保护推理载荷（protected_reasoning_untrusted）时才归类为推理拒绝。
    let has_details = error
        .get("details")
        .and_then(Value::as_array)
        .is_some_and(|details| !details.is_empty());
    if protected_reasoning_untrusted && !has_details {
        let normalized = raw_message.trim().to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "" | "request contains an invalid argument"
                | "request contains an invalid argument."
                | "invalid argument"
                | "invalid argument."
        ) {
            return Some(common::plugin_error(
                ErrorKind::ProtectedReasoningRejected,
                "Antigravity rejected protected reasoning replay",
            ));
        }
    }
    None
}

pub(crate) fn upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    if let Some(signal) = detect_account_hold(status, body) {
        let message = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!("Antigravity account requires intervention (HTTP {status})")
            });
        return stravia_vendor_common::account_hold::account_hold_error(signal, status, message);
    }
    let mut error = common::upstream_error(status, headers, body);
    let Some(base_kind) = error.kind.model_error_kind() else {
        return error;
    };
    let payload = serde_json::from_slice::<Value>(body).ok();
    let google_error = payload.as_ref().and_then(|value| value.get("error"));
    let details = google_error
        .map(parse_google_rpc_details)
        .unwrap_or_default();
    let message = google_error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(&error.message);
    let quota_reset = (status == 429)
        .then(|| reported_quota_reset(message))
        .flatten();
    let retry_after = error
        .kind
        .retry_after()
        .or(details.retry_delay)
        .or(quota_reset);
    if status == 429 && retry_after.is_none() {
        // 既无 HTTP Retry-After 也无 Google RetryInfo/quotaResetDelay 的 429：
        // 按同类 Provider 非法请求处理，由宿主跳过同 vendor 目标、不计重试/冷却并缓存该请求指纹。
        error.kind = ErrorKind::upstream_vendor_invalid_request();
        return error;
    }
    let kind = if status == 429 {
        let quota_reason = details.reason.as_deref().is_some_and(|reason| {
            reason.eq_ignore_ascii_case("QUOTA_EXHAUSTED")
                || reason.eq_ignore_ascii_case("INSUFFICIENT_G1_CREDITS_BALANCE")
        });
        if quota_reason || quota_reset.is_some() {
            AiErrorKind::QuotaExceeded
        } else {
            base_kind
        }
    } else {
        base_kind
    };
    error.kind = ErrorKind::upstream(Some(kind), retry_after);
    error
}

#[derive(Default)]
pub(crate) struct GoogleRpcErrorDetails {
    reason: Option<String>,
    pub(crate) retry_delay: Option<Duration>,
}

pub(crate) fn parse_google_rpc_details(error: &Value) -> GoogleRpcErrorDetails {
    let mut out = GoogleRpcErrorDetails::default();
    let mut quota_reset_delay = None;
    let Some(details) = error.get("details").and_then(Value::as_array) else {
        return out;
    };
    for detail in details {
        let Some(kind) = detail.get("@type").and_then(Value::as_str) else {
            continue;
        };
        if kind == GOOGLE_RPC_RETRY_INFO {
            if out.retry_delay.is_none()
                && let Some(delay) = detail
                    .get("retryDelay")
                    .and_then(Value::as_str)
                    .and_then(parse_go_duration)
            {
                out.retry_delay = Some(delay);
            }
        } else if kind == GOOGLE_RPC_ERROR_INFO {
            if out.reason.is_none()
                && let Some(reason) = detail
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                out.reason = Some(reason.to_owned());
            }
            if quota_reset_delay.is_none()
                && let Some(delay) = detail
                    .pointer("/metadata/quotaResetDelay")
                    .and_then(Value::as_str)
                    .and_then(parse_go_duration)
            {
                quota_reset_delay = Some(delay);
            }
        }
    }
    if out.retry_delay.is_none() {
        out.retry_delay = quota_reset_delay;
    }
    out
}

/// Antigravity 有时只在 429 的额度拒绝文案中报告明确的重置时长。
pub(crate) fn reported_quota_reset(message: &str) -> Option<Duration> {
    let (reason, reset) = message.split_once(". Resets in ")?;
    let reason = reason.to_ascii_lowercase();
    if !["usage limit reached", "quota reached", "quota exhausted"]
        .iter()
        .any(|marker| reason.contains(marker))
    {
        return None;
    }
    let duration = reset.split_ascii_whitespace().next()?.strip_suffix('.')?;
    parse_go_duration(duration).filter(|delay| !delay.is_zero())
}

fn parse_go_duration(raw: &str) -> Option<Duration> {
    let mut rest = raw.trim();
    if rest.is_empty() || rest.starts_with('-') {
        return None;
    }
    if let Some(stripped) = rest.strip_prefix('+') {
        rest = stripped;
    }
    if rest.is_empty() {
        return None;
    }
    let mut total_nanos: u128 = 0;
    while !rest.is_empty() {
        let int_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (int_str, after_int) = rest.split_at(int_len);
        let (frac_str, after_num) = if let Some(after_dot) = after_int.strip_prefix('.') {
            let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            after_dot.split_at(frac_len)
        } else {
            ("", after_int)
        };
        if int_str.is_empty() && frac_str.is_empty() {
            return None;
        }
        let int_val: u128 = if int_str.is_empty() {
            0
        } else {
            int_str.parse().ok()?
        };
        let (unit_ns, next) = if let Some(r) = after_num.strip_prefix("ns") {
            (1_u128, r)
        } else if let Some(r) = after_num
            .strip_prefix("us")
            .or_else(|| after_num.strip_prefix("µs"))
            .or_else(|| after_num.strip_prefix("μs"))
        {
            (1_000_u128, r)
        } else if let Some(r) = after_num.strip_prefix("ms") {
            (1_000_000_u128, r)
        } else if let Some(r) = after_num.strip_prefix('s') {
            (1_000_000_000_u128, r)
        } else if let Some(r) = after_num.strip_prefix('m') {
            (60_u128 * 1_000_000_000, r)
        } else {
            let r = after_num.strip_prefix('h')?;
            (3_600_u128 * 1_000_000_000, r)
        };
        let mut part_nanos = int_val.saturating_mul(unit_ns);
        if !frac_str.is_empty() {
            // 截断到最多 12 位小数避免 10^n 溢出，同时保留完整纳秒精度。
            let trimmed = &frac_str[..frac_str.len().min(12)];
            let frac_val: u128 = trimmed.parse().ok()?;
            let scale = 10_u128.pow(trimmed.len() as u32);
            part_nanos = part_nanos.saturating_add(frac_val.saturating_mul(unit_ns) / scale);
        }
        total_nanos = total_nanos.saturating_add(part_nanos);
        rest = next;
    }
    if total_nanos == 0 {
        return None;
    }
    let secs = (total_nanos / 1_000_000_000).min(u64::MAX as u128) as u64;
    let nanos = (total_nanos % 1_000_000_000) as u32;
    Some(Duration::new(secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_go_duration_handles_google_rpc_formats() {
        assert_eq!(parse_go_duration("0.5s"), Some(Duration::from_millis(500)));
        assert_eq!(
            parse_go_duration("0.201506475s"),
            Some(Duration::from_nanos(201_506_475))
        );
        assert_eq!(parse_go_duration("2m30s"), Some(Duration::from_secs(150)));
        assert_eq!(parse_go_duration("1h30m"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_go_duration("200ms"), Some(Duration::from_millis(200)));
        assert_eq!(parse_go_duration("0s"), None);
        assert_eq!(parse_go_duration("-5s"), None);
        assert_eq!(parse_go_duration("invalid"), None);
    }

    #[test]
    fn upstream_error_429_without_retry_info_is_vendor_invalid_request() {
        let headers = Fields::new();
        for body in [
            json!({
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "rate limited",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "RATE_LIMIT_EXCEEDED"
                    }]
                }
            }),
            json!({
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Resource has been exhausted (e.g. check quota)."
                }
            }),
            json!({
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "quota exhausted without reset delay",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "QUOTA_EXHAUSTED"
                    }]
                }
            }),
        ] {
            let body = serde_json::to_vec(&body).unwrap();
            let error = upstream_error(429, &headers, &body);
            assert!(error.kind.is_vendor_invalid_request());
            assert!(error.kind.is_upstream_failure());
            assert_eq!(
                error.kind.model_error_kind(),
                Some(AiErrorKind::InvalidRequest)
            );
            assert_eq!(error.kind.retry_after(), None);
        }
    }

    #[test]
    fn upstream_error_429_with_http_retry_after_header_stays_rate_limit() {
        let mut headers = Fields::new();
        headers.append("Retry-After", b"12".to_vec());
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "Resource has been exhausted (e.g. check quota)."
            }
        }))
        .unwrap();
        let error = upstream_error(429, &headers, &body);
        assert!(!error.kind.is_vendor_invalid_request());
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(12)));
    }

    #[test]
    fn upstream_429_extracts_explicit_quota_reset_from_message() {
        for (message, seconds) in [
            (
                "5-hour third-party usage limit reached. Switch to Gemini models or wait for your limit to reset. Resets in 3h27m38s.",
                12_458,
            ),
            (
                "Third-party quota reached. Please switch to Gemini models. Resets in 47h25m42s.",
                170_742,
            ),
            (
                "Individual quota reached. Please upgrade your subscription. Resets in 39h35m7s.",
                142_507,
            ),
        ] {
            let body = serde_json::to_vec(&json!({"error": {"message": message}})).unwrap();
            let error = upstream_error(429, &Fields::new(), &body);
            assert_eq!(
                error.kind.model_error_kind(),
                Some(AiErrorKind::QuotaExceeded)
            );
            assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(seconds)));
        }
        for message in [
            "Individual quota reached. Resets in unknown.",
            "Temporarily unavailable. Resets in 3h.",
        ] {
            let body = serde_json::to_vec(&json!({"error": {"message": message}})).unwrap();
            let error = upstream_error(429, &Fields::new(), &body);
            assert!(error.kind.is_vendor_invalid_request());
            assert_eq!(error.kind.retry_after(), None);
        }
    }

    #[test]
    fn upstream_error_429_with_google_retry_info_preserves_rate_limit_and_delay() {
        let headers = Fields::new();
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "slow down",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "RATE_LIMIT_EXCEEDED"
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "4.5s"
                    }
                ]
            }
        }))
        .unwrap();
        let error = upstream_error(429, &headers, &body);
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_millis(4_500)));
    }

    #[test]
    fn upstream_error_429_quota_exhausted_stays_quota_exceeded_with_reset_delay() {
        let headers = Fields::new();
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "quota exhausted",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "QUOTA_EXHAUSTED",
                    "metadata": {
                        "quotaResetDelay": "2h15m"
                    }
                }]
            }
        }))
        .unwrap();
        let error = upstream_error(429, &headers, &body);
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(8_100)));
    }

    #[test]
    fn upstream_error_503_extracts_retry_delay_without_reclassifying() {
        let headers = Fields::new();
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": 503,
                "status": "UNAVAILABLE",
                "message": "capacity exhausted",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.RetryInfo",
                    "retryDelay": "1.5s"
                }]
            }
        }))
        .unwrap();
        let error = upstream_error(503, &headers, &body);
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::ServiceUnavailable)
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_millis(1_500)));
    }

    #[test]
    fn endpoint_from_load_code_assist_switches_only_on_gcp_tos() {
        assert_eq!(
            endpoint_from_load_code_assist(&json!({
                "paidTier": {"id": "g1-ultra-tier", "usesGcpTos": true}
            })),
            crate::aicode::CcpaEndpoint::Prod
        );
        assert_eq!(
            endpoint_from_load_code_assist(&json!({
                "paidTier": {"id": "g1-pro-tier", "usesGcpTos": false}
            })),
            crate::aicode::CcpaEndpoint::Daily
        );
        assert_eq!(
            endpoint_from_load_code_assist(&json!({
                "currentTier": {"id": "standard-tier"}
            })),
            crate::aicode::CcpaEndpoint::Daily
        );
    }

    #[test]
    fn extracts_validation_and_appeal_urls_from_google_rpc_errors() {
        let validation_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "message": "Verify your account to continue.",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "VALIDATION_REQUIRED",
                        "metadata": {
                            "validation_url": "https://accounts.google.com/v3/signin/continue?plt=abc",
                            "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                        }
                    }
                ]
            }
        }))
        .unwrap();
        assert_eq!(
            extract_verification_from_error_body(403, &validation_body),
            Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some("https://accounts.google.com/v3/signin/continue?plt=abc".into()),
                learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
            })
        );

        let appeal_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "message": "Account suspended",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {
                        "appeal_url": "https://accounts.google.com/appeal?id=123",
                        "appeal_url_link_text": "Submit Appeal"
                    }
                }]
            }
        }))
        .unwrap();
        assert_eq!(
            extract_verification_from_error_body(403, &appeal_body),
            Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Appeal,
                url: Some("https://accounts.google.com/appeal?id=123".into()),
                learn_more_url: None,
            })
        );

        // Falls back to google.rpc.Help when ErrorInfo omits metadata URLs.
        let help_only_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "message": "Verify your account to continue.",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "VALIDATION_REQUIRED"
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.Help",
                        "links": [
                            {"description": "Learn more", "url": "https://support.google.com/accounts?p=al_alert"},
                            {"description": "Verify your account", "url": "https://accounts.google.com/v3/signin/continue?plt=help"}
                        ]
                    }
                ]
            }
        }))
        .unwrap();
        assert_eq!(
            extract_verification_from_error_body(403, &help_only_body),
            Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some("https://accounts.google.com/v3/signin/continue?plt=help".into()),
                learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
            })
        );

        // Ignores unsafe schemes and non-verification 403 errors.
        let unsafe_url_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "Verify your account to continue.",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {
                        "validation_url": "javascript:alert(1)"
                    }
                }]
            }
        }))
        .unwrap();
        assert_eq!(
            extract_verification_from_error_body(403, &unsafe_url_body),
            Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: None,
                learn_more_url: None,
            })
        );

        let unrelated_403 = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "Permission denied on resource"
            }
        }))
        .unwrap();
        assert_eq!(
            extract_verification_from_error_body(403, &unrelated_403),
            None
        );
    }

    #[test]
    fn extracts_verification_from_load_code_assist_ineligible_tiers() {
        let payload = json!({
            "ineligibleTiers": [{
                "reasonCode": "VALIDATION_REQUIRED",
                "validationUrl": "https://accounts.google.com/v3/signin/continue?plt=lca",
                "validationLearnMoreUrl": "https://support.google.com/accounts?p=al_alert"
            }]
        });
        assert_eq!(
            extract_verification_from_load_code_assist(&payload),
            Some(AllowanceVerification {
                kind: AllowanceVerificationKind::Verify,
                url: Some("https://accounts.google.com/v3/signin/continue?plt=lca".into()),
                learn_more_url: Some("https://support.google.com/accounts?p=al_alert".into()),
            })
        );
    }

    #[test]
    fn detect_account_hold_matches_verification_tos_and_excludes_scope_and_tier() {
        let validation_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "Verify your account to continue.",
                "details": [{
                    "@type": GOOGLE_RPC_ERROR_INFO,
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {
                        "validation_url": "https://accounts.google.com/signin/continue?plt=abc",
                        "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                    }
                }]
            }
        }))
        .unwrap();
        let signal = detect_account_hold(403, &validation_body).expect("validation hold");
        assert_eq!(
            signal.reason,
            stravia_vendor_sdk::AccountHoldReason::VerificationRequired
        );
        assert_eq!(
            signal.action_url.as_deref(),
            Some("https://accounts.google.com/signin/continue?plt=abc")
        );
        assert_eq!(
            signal.learn_more_url.as_deref(),
            Some("https://support.google.com/accounts?p=al_alert")
        );

        let tos_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "This service has been disabled in this account for violation of Terms of Service."
            }
        }))
        .unwrap();
        let tos_signal = detect_account_hold(403, &tos_body).expect("tos hold");
        assert_eq!(
            tos_signal.reason,
            stravia_vendor_sdk::AccountHoldReason::AppealRequired
        );

        let scope_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "Request had insufficient authentication scopes.",
                "details": [{
                    "@type": GOOGLE_RPC_ERROR_INFO,
                    "reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
                }]
            }
        }))
        .unwrap();
        assert_eq!(detect_account_hold(403, &scope_body), None);

        let tier_body = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "details": [{
                    "@type": GOOGLE_RPC_ERROR_INFO,
                    "reason": "USER_TIER_NOT_ENTITLED",
                    "metadata": { "resolved_tier": "standard-tier" }
                }]
            }
        }))
        .unwrap();
        assert_eq!(detect_account_hold(403, &tier_body), None);

        let bare_403 = serde_json::to_vec(&json!({
            "error": {
                "code": 403,
                "message": "You do not have a valid license of this product."
            }
        }))
        .unwrap();
        assert_eq!(detect_account_hold(403, &bare_403), None);
    }

    #[test]
    fn inference_upstream_error_classifies_gemini_and_anthropic_signature_rejections() {
        let headers = Fields::new();
        for body in [
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Invalid thought signature."
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Corrupted thought_signature in contents[1].parts[0]"
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Unable to submit request because thoughtSignature is malformed"
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#
                }
            }),
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "Invalid `signature` in `thinking` block"
                }
            }),
        ] {
            let bytes = serde_json::to_vec(&body).unwrap();
            let err = inference_upstream_error(400, &headers, &bytes, false, false);
            assert!(
                matches!(err.kind, ErrorKind::ProtectedReasoningRejected),
                "expected ProtectedReasoningRejected for {body}, got {err:?}"
            );
            assert_eq!(err.upstream_status, Some(400));

            // After output has already been emitted, never trigger replay recovery.
            let after_output = inference_upstream_error(400, &headers, &bytes, true, true);
            assert!(
                !matches!(after_output.kind, ErrorKind::ProtectedReasoningRejected),
                "must not classify after emitted_output for {body}"
            );
        }
    }

    #[test]
    fn inference_upstream_error_gates_opaque_invalid_argument_on_untrusted_flag() {
        let headers = Fields::new();
        let opaque = serde_json::to_vec(&json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Request contains an invalid argument."
            }
        }))
        .unwrap();

        let untrusted = inference_upstream_error(400, &headers, &opaque, false, true);
        assert!(matches!(
            untrusted.kind,
            ErrorKind::ProtectedReasoningRejected
        ));
        assert_eq!(untrusted.upstream_status, Some(400));

        let trusted = inference_upstream_error(400, &headers, &opaque, false, false);
        assert_eq!(
            trusted.kind.model_error_kind(),
            Some(AiErrorKind::InvalidRequest)
        );

        // Specific non-signature 400 errors must never be misclassified even when untrusted.
        for specific in [
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Function call is missing a thought_signature"
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Request is missing required field"
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "Request contains an invalid argument.",
                    "details": [{"@type": "type.googleapis.com/google.rpc.BadRequest"}]
                }
            }),
            json!({
                "error": {
                    "code": 500,
                    "status": "INTERNAL",
                    "message": "Invalid thought signature"
                }
            }),
        ] {
            let status = specific["error"]["code"].as_u64().unwrap() as u16;
            let bytes = serde_json::to_vec(&specific).unwrap();
            let err = inference_upstream_error(status, &headers, &bytes, false, true);
            assert!(
                !matches!(err.kind, ErrorKind::ProtectedReasoningRejected),
                "must not misclassify {specific}: got {err:?}"
            );
        }
    }
}
