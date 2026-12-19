use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stravia_protocol_contract::protocol::ir::{AiResponse, AiStreamDelta};
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::{
    DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
    net::Request, read_http_body,
};

use crate::{
    client,
    selector::{self, SelectorTable, Variant},
};

#[cfg(target_arch = "wasm32")]
const ROUTE_STATE_KEY: &str = "antigravity-routing-v1";
const CONFIG_TTL_MS: i64 = 15 * 60 * 1000;
const SCOPE_COOLDOWN_MS: i64 = 60 * 60 * 1000;
#[cfg(target_arch = "wasm32")]
const MAX_CAS_ATTEMPTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApiBackend {
    Auto,
    Ccpa,
    Aicode,
}

impl ApiBackend {
    pub(crate) fn from_provider(provider: &ProviderSnapshot) -> Result<Self, PluginError> {
        match provider.options.get(crate::API_BACKEND_OPTION) {
            None | Some(Value::Null) => Ok(Self::Ccpa),
            Some(Value::String(raw)) => match raw.trim() {
                "" | "ccpa" => Ok(Self::Ccpa),
                "auto" => Ok(Self::Auto),
                "aicode" => Ok(Self::Aicode),
                _ => Err(plugin_error(
                    ErrorKind::Invalid,
                    "Antigravity api_backend must be ccpa, auto, or aicode",
                )),
            },
            Some(_) => Err(plugin_error(
                ErrorKind::Invalid,
                "Antigravity api_backend must be a string",
            )),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RouteState {
    #[serde(default)]
    pub migration_enabled: bool,
    #[serde(default)]
    pub config_fetched_at_ms: i64,
    #[serde(default)]
    pub user_tier: Option<String>,
    #[serde(default)]
    pub tier_display_name: Option<String>,
    #[serde(default)]
    pub scope_missing_until_ms: Option<i64>,
    #[serde(default)]
    pub experience_map: BTreeMap<String, String>,
}

impl RouteState {
    pub(crate) fn is_scope_cooldown_active(&self, now_ms: i64) -> bool {
        self.scope_missing_until_ms
            .is_some_and(|until| now_ms < until)
    }

    pub(crate) fn is_config_fresh(&self, now_ms: i64) -> bool {
        self.config_fetched_at_ms > 0
            && now_ms.saturating_sub(self.config_fetched_at_ms) < CONFIG_TTL_MS
    }
}

pub(crate) enum ResolvedBackend {
    Ccpa,
    Aicode { forced: bool, state: RouteState },
}

pub(crate) enum InferOutcome {
    Completed(Box<AiResponse>, Vec<AiStreamDelta>),
    FallbackCcpa,
}

#[derive(Debug)]
pub(crate) struct HttpFailureDetail {
    pub error: PluginError,
    pub status: Option<u16>,
    pub body: Vec<u8>,
}

pub(crate) struct LicenseInfo {
    pub user_tier: Option<String>,
    pub tier_display_name: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct ParsedConfig {
    pub migration_enabled: bool,
    pub experience_map: BTreeMap<String, String>,
}

/// Read-only load of provider-scoped routing state. Returns defaults when
/// provider state is absent or unavailable (e.g., pre-creation auth sessions).
pub(crate) fn load_route_state() -> RouteState {
    #[cfg(target_arch = "wasm32")]
    {
        let Ok(cell) = stravia_vendor_sdk::state::open(
            stravia_vendor_sdk::state::Scope::Provider,
            ROUTE_STATE_KEY,
        ) else {
            return RouteState::default();
        };
        let Ok(snapshot) = cell.load() else {
            return RouteState::default();
        };
        snapshot
            .payload
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<RouteState>(bytes).ok())
            .unwrap_or_default()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        RouteState::default()
    }
}

/// Best-effort CAS update of provider-scoped routing state. Silently skips when
/// provider state is unsupported (e.g., pre-creation onboarding or native unit tests).
pub(crate) fn update_route_state(mut mutate: impl FnMut(&mut RouteState)) {
    #[cfg(target_arch = "wasm32")]
    {
        let Ok(cell) = stravia_vendor_sdk::state::open(
            stravia_vendor_sdk::state::Scope::Provider,
            ROUTE_STATE_KEY,
        ) else {
            return;
        };
        for _ in 0..MAX_CAS_ATTEMPTS {
            let Ok(snapshot) = cell.load() else {
                return;
            };
            let mut state = snapshot
                .payload
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<RouteState>(bytes).ok())
                .unwrap_or_default();
            mutate(&mut state);
            let Ok(bytes) = serde_json::to_vec(&state) else {
                return;
            };
            // 同一份已加载的路由状态无需再等写租约；变更仍按原修订号 CAS。
            if snapshot.payload.as_deref() == Some(bytes.as_slice()) {
                return;
            }
            match cell.compare_exchange(snapshot.revision, Some(&bytes)) {
                Ok(()) => return,
                Err(stravia_vendor_sdk::state::Error::Conflict) => continue,
                Err(_) => return,
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut state = RouteState::default();
        mutate(&mut state);
    }
}

pub(crate) fn base_url(provider: &ProviderSnapshot) -> &str {
    if client::is_google_managed_root(provider) {
        crate::AICODE_BASE_URL
    } else {
        provider.base_url.trim().trim_end_matches('/')
    }
}

pub(crate) fn endpoint(provider: &ProviderSnapshot, rpc: &str) -> String {
    format!("{}/v1alpha:{rpc}", base_url(provider))
}

pub(crate) fn resolve_inference_backend(
    provider: &ProviderSnapshot,
) -> Result<ResolvedBackend, PluginError> {
    let backend = ApiBackend::from_provider(provider)?;
    match backend {
        ApiBackend::Ccpa => Ok(ResolvedBackend::Ccpa),
        ApiBackend::Aicode => Ok(ResolvedBackend::Aicode {
            forced: true,
            state: load_route_state(),
        }),
        ApiBackend::Auto => {
            let state = load_route_state();
            let now_ms = chrono::Utc::now().timestamp_millis();
            if state.migration_enabled && !state.is_scope_cooldown_active(now_ms) {
                Ok(ResolvedBackend::Aicode {
                    forced: false,
                    state,
                })
            } else {
                Ok(ResolvedBackend::Ccpa)
            }
        }
    }
}

pub(crate) fn get_json(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    rpc: &str,
) -> Result<Value, Box<HttpFailureDetail>> {
    let headers = client::get_headers(provider).map_err(|error| {
        Box::new(HttpFailureDetail {
            error,
            status: None,
            body: Vec::new(),
        })
    })?;
    let response = client::http_start(
        host,
        Request {
            method: "GET".into(),
            url: endpoint(provider, rpc),
            headers,
            body: Vec::new(),
        },
    )
    .map_err(|error| {
        Box::new(HttpFailureDetail {
            error,
            status: None,
            body: Vec::new(),
        })
    })?;
    let status = response.status().map_err(|error| {
        Box::new(HttpFailureDetail {
            error,
            status: None,
            body: Vec::new(),
        })
    })?;
    let resp_headers = response.headers().map_err(|error| {
        Box::new(HttpFailureDetail {
            error,
            status: Some(status),
            body: Vec::new(),
        })
    })?;
    let body = read_http_body(&response, client::MAX_JSON_BODY).map_err(|error| {
        Box::new(HttpFailureDetail {
            error,
            status: Some(status),
            body: Vec::new(),
        })
    })?;
    if !(200..300).contains(&status) {
        return Err(Box::new(HttpFailureDetail {
            error: client::upstream_error(status, &resp_headers, &body),
            status: Some(status),
            body,
        }));
    }
    serde_json::from_slice(&body).map_err(|_| {
        Box::new(HttpFailureDetail {
            error: plugin_error(
                ErrorKind::upstream_unknown(),
                "Antigravity AICode response is not valid JSON",
            ),
            status: Some(status),
            body,
        })
    })
}

pub(crate) fn fetch_config(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<Value, Box<HttpFailureDetail>> {
    let payload = get_json(host, provider, "fetchConfig")?;
    let parsed = parse_config(&payload);
    let now_ms = chrono::Utc::now().timestamp_millis();
    update_route_state(|state| {
        state.migration_enabled = parsed.migration_enabled;
        state.config_fetched_at_ms = now_ms;
        state.scope_missing_until_ms = None;
        if !parsed.experience_map.is_empty() {
            state.experience_map = parsed.experience_map.clone();
        }
    });
    Ok(payload)
}

/// Best-effort refresh of `fetchConfig` during `Auto` discovery so Stravia picks up
/// `enable-inference-traffic-migration` and experience mappings without blocking CCPA.
pub(crate) fn refresh_config_best_effort(host: &GuestHost, provider: &ProviderSnapshot) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let state = load_route_state();
    if state.is_scope_cooldown_active(now_ms) || state.is_config_fresh(now_ms) {
        return;
    }
    if let Err(failure) = fetch_config(host, provider)
        && failure
            .status
            .is_some_and(|status| is_insufficient_scope(status, &failure.body))
    {
        record_scope_cooldown(now_ms);
    }
}

pub(crate) fn fetch_licenses(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<LicenseInfo, Box<HttpFailureDetail>> {
    let payload = get_json(host, provider, "fetchLicenses")?;
    let info = parse_licenses(&payload);
    if info.user_tier.is_some() || info.tier_display_name.is_some() {
        update_route_state(|state| {
            if let Some(tier) = &info.user_tier {
                state.user_tier = Some(tier.clone());
            }
            if let Some(name) = &info.tier_display_name {
                state.tier_display_name = Some(name.clone());
            }
            state.scope_missing_until_ms = None;
        });
    }
    Ok(info)
}

pub(crate) fn fetch_quota_status(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<Value, Box<HttpFailureDetail>> {
    get_json(host, provider, "fetchQuotaStatus")
}

pub(crate) fn record_scope_cooldown(now_ms: i64) {
    update_route_state(|state| {
        state.scope_missing_until_ms = Some(now_ms.saturating_add(SCOPE_COOLDOWN_MS));
    });
}

pub(crate) fn parse_config(payload: &Value) -> ParsedConfig {
    let mut parsed = ParsedConfig::default();
    if let Some(flags) = payload
        .pointer("/experimentConfig/experimentFlags")
        .and_then(Value::as_array)
    {
        for flag in flags {
            if flag.get("name").and_then(Value::as_str)
                == Some("enable-inference-traffic-migration")
                && let Some(enabled) = flag.get("boolValue").and_then(Value::as_bool)
            {
                parsed.migration_enabled = enabled;
            }
        }
    }
    if let Some(experiences) = payload
        .get("availableExperiences")
        .and_then(Value::as_array)
    {
        for exp in experiences {
            let Some(name) = exp
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if exp
                .as_object()
                .is_some_and(|obj| is_orchestrator_experience(name, obj))
            {
                continue;
            }
            parsed.experience_map.insert(name.into(), name.into());
            if let Some(model_id) = exp
                .pointer("/model/modelId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parsed
                    .experience_map
                    .entry(model_id.into())
                    .or_insert_with(|| name.into());
            }
        }
    }
    parsed
}

pub(crate) fn parse_licenses(payload: &Value) -> LicenseInfo {
    let first = payload
        .get("licenses")
        .and_then(Value::as_array)
        .and_then(|list| list.first());
    let user_tier = first
        .and_then(|license| license.get("userTier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tier_display_name = first
        .and_then(|license| {
            license
                .get("tierDisplayName")
                .or_else(|| license.get("displayName"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    LicenseInfo {
        user_tier,
        tier_display_name,
    }
}

pub(crate) fn is_insufficient_scope(status: u16, body: &[u8]) -> bool {
    if status != 403 {
        return false;
    }
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        if let Some(details) = value.pointer("/error/details").and_then(Value::as_array) {
            for detail in details {
                if detail
                    .get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| {
                        r.eq_ignore_ascii_case("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
                            || r.eq_ignore_ascii_case("INSUFFICIENT_SCOPE")
                    })
                {
                    return true;
                }
            }
        }
        if let Some(message) = value.pointer("/error/message").and_then(Value::as_str) {
            let lower = message.to_ascii_lowercase();
            if lower.contains("insufficient authentication scopes")
                || lower.contains("insufficient_scope")
                || lower.contains("auth/aicode")
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn extract_resolved_tier(status: u16, body: &[u8]) -> Option<String> {
    if status != 403 {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let details = value.pointer("/error/details")?.as_array()?;
    for detail in details {
        if detail.get("reason").and_then(Value::as_str) == Some("USER_TIER_NOT_ENTITLED")
            && let Some(tier) = detail
                .pointer("/metadata/resolved_tier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Some(tier.to_owned());
        }
    }
    None
}

pub(crate) fn resolve_experience<'a>(state: &'a RouteState, model: &'a str) -> &'a str {
    state
        .experience_map
        .get(model)
        .map(String::as_str)
        .unwrap_or(model)
}

fn resolve_user_tier(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    state: &mut RouteState,
    forced: bool,
) -> Result<Option<String>, PluginError> {
    if let Some(tier) = state
        .user_tier
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(tier.to_owned()));
    }
    if let Some(tier) = client::credential(provider, "user_tier") {
        state.user_tier = Some(tier.to_owned());
        return Ok(Some(tier.to_owned()));
    }
    match fetch_licenses(host, provider) {
        Ok(info) => {
            if let Some(tier) = info.user_tier {
                state.user_tier = Some(tier.clone());
                return Ok(Some(tier));
            }
            Ok(None)
        }
        Err(failure) => {
            if failure
                .status
                .is_some_and(|status| is_insufficient_scope(status, &failure.body))
            {
                record_scope_cooldown(chrono::Utc::now().timestamp_millis());
                if forced {
                    return Err(plugin_error(
                        ErrorKind::Auth,
                        "Antigravity AICode requires the auth/aicode OAuth scope; re-authorize the account",
                    ));
                }
            }
            Ok(None)
        }
    }
}

/// Builds a flat `google.gca.aicode.v1main.GenerateContentRequest` payload matching
/// `agy 1.5.20` `(*aicodeConverter).ToRequestPayload`, including mutual exclusion of
/// `thinkingLevel` and `thinkingBudget` inside `generationConfig.thinkingConfig`.
pub(crate) fn build_request_body(
    body: &Value,
    experience: &str,
    labels: &Value,
    user_tier: Option<&str>,
) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("aicode".into(), json!({ "experience": experience }));
    if let Some(source) = body.as_object() {
        for key in [
            "contents",
            "systemInstruction",
            "tools",
            "toolConfig",
            "safetySettings",
            "generationConfig",
            "sessionId",
        ] {
            if let Some(value) = source.get(key) {
                let mut cloned = value.clone();
                if key == "generationConfig" {
                    align_generation_config(&mut cloned);
                }
                out.insert(key.into(), cloned);
            }
        }
    }
    out.insert("labels".into(), labels.clone());
    if let Some(tier) = user_tier.map(str::trim).filter(|s| !s.is_empty()) {
        out.insert("entitlement".into(), json!({ "userTier": tier }));
    }
    Value::Object(out)
}

/// 两个 AICode 服务都显式保留 responseMimeType，且 level 与 budget 不能同时提交。
pub(super) fn align_generation_config(gen_config: &mut Value) {
    if let Some(config) = gen_config.as_object_mut() {
        config
            .entry("responseMimeType")
            .or_insert_with(|| Value::String(String::new()));
    }
    let Some(thinking) = gen_config
        .get_mut("thinkingConfig")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let has_active_level = match thinking.get("thinkingLevel") {
        Some(Value::String(s)) => !s.is_empty() && s != "THINKING_LEVEL_UNSPECIFIED",
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    };
    if has_active_level {
        thinking.remove("thinkingBudget");
    } else if thinking.contains_key("thinkingLevel") {
        thinking.remove("thinkingLevel");
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn infer(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    model: &str,
    body: &Value,
    labels: &Value,
    forced: bool,
    tool_name_map: Option<&crate::acp::ToolNameMap>,
    protected_reasoning_untrusted: bool,
    state: &mut RouteState,
) -> Result<InferOutcome, PluginError> {
    let experience = resolve_experience(state, model).to_owned();
    let mut user_tier = resolve_user_tier(host, provider, state, forced)?;
    let url = format!("{}?alt=sse", endpoint(provider, "streamGenerateContent"));
    for attempt in 0..2 {
        let payload = build_request_body(body, &experience, labels, user_tier.as_deref());
        let bytes = serde_json::to_vec(&payload).map_err(|_| {
            plugin_error(
                ErrorKind::Invalid,
                "Antigravity AICode request could not be encoded",
            )
        })?;
        let headers = client::headers(provider)?;
        let response = client::http_start(
            host,
            Request {
                method: "POST".into(),
                url: url.clone(),
                headers,
                body: bytes,
            },
        )?;
        let status = response.status()?;
        if !(200..300).contains(&status) {
            let resp_headers = response.headers()?;
            let err_bytes = read_http_body(&response, client::MAX_JSON_BODY)?;
            if is_insufficient_scope(status, &err_bytes) {
                record_scope_cooldown(chrono::Utc::now().timestamp_millis());
                if !forced {
                    return Ok(InferOutcome::FallbackCcpa);
                }
                return Err(plugin_error(
                    ErrorKind::Auth,
                    "Antigravity AICode requires the auth/aicode OAuth scope; re-authorize the account",
                ));
            }
            if attempt == 0
                && let Some(resolved_tier) = extract_resolved_tier(status, &err_bytes)
                && user_tier.as_deref() != Some(resolved_tier.as_str())
            {
                update_route_state(|route| {
                    route.user_tier = Some(resolved_tier.clone());
                });
                state.user_tier = Some(resolved_tier.clone());
                user_tier = Some(resolved_tier);
                continue;
            }
            return Err(client::inference_upstream_error(
                status,
                &resp_headers,
                &err_bytes,
                false,
                protected_reasoning_untrusted,
            ));
        }
        let (decoded, terminal_deltas) = crate::wire::read_inference_response(
            host,
            response,
            tool_name_map,
            protected_reasoning_untrusted,
        )?;
        return Ok(InferOutcome::Completed(Box::new(decoded), terminal_deltas));
    }
    unreachable!("bounded AICode inference loop always returns within two attempts")
}

fn is_orchestrator_experience(name: &str, exp: &serde_json::Map<String, Value>) -> bool {
    if selector::is_orchestrator_id(name) {
        return true;
    }
    if let Some(model) = exp.get("model").and_then(Value::as_object) {
        if model
            .get("modelId")
            .and_then(Value::as_str)
            .is_some_and(selector::is_orchestrator_id)
        {
            return true;
        }
        if model
            .get("displayName")
            .and_then(Value::as_str)
            .is_some_and(selector::is_orchestrator_display_name)
        {
            return true;
        }
    }
    exp.get("surfaceConfig")
        .and_then(|surface| surface.get("modelExperiments"))
        .and_then(|exps| exps.get(selector::PLAN_EXECUTE_CONFIG_EXPERIMENT))
        .is_some_and(selector::is_plan_execute_experiment)
}

/// Validate the Business read-only probe without building selector metadata or
/// writing routing state. Tool-only accounts need not have an agent group.
pub(crate) fn valid_business_config(payload: &Value) -> bool {
    let Some(experiences) = payload
        .get("availableExperiences")
        .and_then(Value::as_array)
    else {
        return false;
    };
    let Some(surface) = payload.get("agySurfaceConfig").and_then(Value::as_object) else {
        return false;
    };
    let valid_name = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    let mut grouped = false;
    for key in [
        "agentExperiences",
        "webSearchExperiences",
        "imageGenerationExperiences",
    ] {
        let Some(group) = surface.get(key) else {
            continue;
        };
        if !group.is_object() {
            return false;
        }
        if let Some(names) = group.get("experienceNames") {
            if !names.as_array().is_some_and(|a| a.iter().all(valid_name)) {
                return false;
            }
            grouped = true;
        }
        if let Some(default) = group.get("defaultExperience") {
            if !valid_name(default) {
                return false;
            }
            grouped = true;
        }
    }
    grouped
        && experiences.iter().all(|exp| {
            exp.get("name").is_some_and(valid_name)
                && exp.get("model").is_some_and(Value::is_object)
                && exp.get("surfaceConfig").is_none_or(|config| {
                    config.is_object()
                        && config.get("disabled").is_none_or(Value::is_boolean)
                        && config
                            .get("clientModelEnumName")
                            .is_none_or(Value::is_string)
                })
        })
}

/// Map the channel's fetchConfig to a catalog, rejecting malformed payloads.
/// Only personal v1alpha supports inferring agents from the full inventory.
pub(crate) fn discover_from_config(payload: &Value, channel: &str) -> Option<DiscoverResponse> {
    let business = channel == crate::BUSINESS_CHANNEL;
    if business && !valid_business_config(payload) {
        return None;
    }
    let experiences = payload.get("availableExperiences")?.as_array()?;
    let mut by_name: BTreeMap<&str, &serde_json::Map<String, Value>> = BTreeMap::new();
    for exp in experiences {
        let obj = exp.as_object()?;
        let name = obj.get("name")?.as_str()?.trim();
        if business
            && exp
                .pointer("/surfaceConfig/disabled")
                .and_then(Value::as_bool)
                == Some(true)
        {
            continue;
        }
        if !name.is_empty() && !is_orchestrator_experience(name, obj) {
            by_name.insert(name, obj);
        }
    }

    let surface = payload.get("agySurfaceConfig");
    let extract_group = |key: &str| {
        let group = surface.and_then(|s| s.get(key));
        let default_key = if business {
            "defaultExperience"
        } else {
            "defaultExperienceName"
        };
        let default = group
            .and_then(|g| g.get(default_key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut names: Vec<&str> = group
            .and_then(|g| g.get("experienceNames"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if business && names.is_empty() {
            names.extend(default);
        }
        (names, default)
    };

    let (mut agent_names, default_name) = extract_group("agentExperiences");
    if !business && agent_names.is_empty() {
        agent_names.extend(by_name.keys().copied());
    }
    let (image_names, _) = extract_group("imageGenerationExperiences");
    let (search_names, _) = extract_group("webSearchExperiences");

    let mut seen_agents = BTreeSet::new();
    let mut families: BTreeMap<String, Vec<Variant>> = BTreeMap::new();
    for name in agent_names {
        if !seen_agents.insert(name) {
            continue;
        }
        let Some(exp) = by_name.get(name) else {
            continue;
        };
        let metadata = experience_metadata(exp);
        let slug = selector::user_facing_slug(name);
        let (family, effort) = selector::family_and_effort(slug);
        families.entry(family.into()).or_default().push(Variant {
            id: name.into(),
            model_enum: if business {
                exp.get("surfaceConfig")
                    .and_then(|surface| surface.get("clientModelEnumName"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase)
            } else {
                exp.get("model")
                    .and_then(|model| model.get("baseModelId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            },
            slug: slug.into(),
            effort: effort.map(str::to_owned),
            metadata,
        });
    }

    let mut models = Vec::with_capacity(families.len());
    for (family, variants) in families {
        let selected = default_name
            .and_then(|id| variants.iter().find(|v| v.id == id))
            .or_else(|| {
                variants
                    .iter()
                    .find(|v| v.effort.as_deref() == Some("medium"))
            })
            .unwrap_or(&variants[0]);
        let selected_id = selected.id.clone();
        let mut metadata = selected.metadata.clone();
        let raw_display = by_name
            .get(selected_id.as_str())
            .and_then(|exp| exp.get("model"))
            .and_then(|model| model.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&family);
        let display_name = if let Some(effort) = selected.effort.as_deref()
            && let Some((base, label)) = raw_display.rsplit_once(" (")
            && label
                .strip_suffix(')')
                .is_some_and(|l| l.eq_ignore_ascii_case(effort))
        {
            base
        } else {
            raw_display
        };
        let efforts: Vec<&str> = selector::EFFORTS
            .iter()
            .copied()
            .filter(|effort| variants.iter().any(|v| v.effort.as_deref() == Some(effort)))
            .collect();
        metadata.insert("reasoning_efforts".into(), json!(efforts));
        metadata.insert(
            selector::EXTENSION_KEY.into(),
            serde_json::to_value(SelectorTable {
                default: selected_id.clone(),
                variants,
            })
            .ok()?,
        );
        models.push(DiscoveredModel {
            id: family.clone(),
            display_name: display_name.into(),
            family: Some(family),
            selector: Some(selected_id),
            capabilities: vec!["infer".into()],
            metadata,
        });
    }

    for name in image_names {
        let Some(exp) = by_name.get(name) else {
            continue;
        };
        if let Some(model) = models.iter_mut().find(|m| m.id == name) {
            if !model.capabilities.iter().any(|c| c == "media_image") {
                model.capabilities.push("media_image".into());
            }
            continue;
        }
        let mut metadata = experience_metadata(exp);
        if let Some(modalities) = metadata.get_mut("modalities") {
            modalities["output"] = json!(["image"]);
        }
        let display = exp
            .get("model")
            .and_then(|model| model.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name);
        models.push(DiscoveredModel {
            id: name.into(),
            display_name: display.into(),
            family: Some(name.into()),
            selector: Some(name.into()),
            capabilities: vec!["media_image".into()],
            metadata,
        });
    }

    for name in search_names {
        let Some(exp) = by_name.get(name) else {
            continue;
        };
        let search_meta = json!({"model_id": name});
        if let Some(model) = models.iter_mut().find(|m| m.id == name) {
            if !model.capabilities.iter().any(|c| c == "search") {
                model.capabilities.push("search".into());
            }
            model
                .metadata
                .insert("antigravity_search".into(), search_meta);
            continue;
        }
        let mut metadata = experience_metadata(exp);
        metadata.remove("modalities");
        metadata.insert("antigravity_search".into(), search_meta);
        let display = exp
            .get("model")
            .and_then(|model| model.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name);
        models.push(DiscoveredModel {
            id: name.into(),
            display_name: display.into(),
            family: Some(name.into()),
            selector: Some(name.into()),
            capabilities: vec!["search".into()],
            metadata,
        });
    }

    Some(DiscoverResponse {
        models,
        next_cursor: None,
    })
}

fn experience_metadata(exp: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    let mut metadata = BTreeMap::new();
    let model = exp.get("model").and_then(Value::as_object);
    for field in ["apiProvider", "modelProvider"] {
        if let Some(value) = model.and_then(|m| m.get(field)).or_else(|| exp.get(field)) {
            metadata.insert(field.into(), value.clone());
        }
    }
    let mut input = vec!["text"];
    if let Some(features) = model
        .and_then(|m| m.get("supportedFeatures"))
        .and_then(Value::as_array)
    {
        for feature in features.iter().filter_map(Value::as_str) {
            match feature {
                "IMAGE_INPUT" | "IMAGES" if !input.contains(&"image") => input.push("image"),
                "VIDEO_INPUT" | "VIDEO" if !input.contains(&"video") => input.push("video"),
                "PDF_INPUT" | "PDF" if !input.contains(&"pdf") => input.push("pdf"),
                _ => {}
            }
        }
    }
    metadata.insert(
        "modalities".into(),
        json!({"input": input, "output": ["text"]}),
    );
    let output_limit = model
        .and_then(|m| m.get("outputTokenLimit"))
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|&n| n > 0);
    if let Some(output_limit) = output_limit {
        metadata.insert("maxOutputTokens".into(), json!(output_limit));
    }
    if let Some(limit) = model
        .and_then(|m| m.get("inputTokenLimit"))
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
    {
        let experiments: BTreeMap<&str, &Value> = exp
            .get("surfaceConfig")
            .and_then(|sc| sc.get("modelExperiments"))
            .and_then(Value::as_object)
            .map(|map| map.iter().map(|(k, v)| (k.as_str(), v)).collect())
            .unwrap_or_default();
        let compaction_context = crate::catalog::resolve_compaction_context_limit(
            limit,
            output_limit.map(i64::from),
            metadata.get("apiProvider"),
            &experiments,
        );
        metadata.insert("limit".into(), json!({"context": compaction_context}));
    }
    if let Some(supports) = model
        .and_then(|m| m.get("supportsThinking"))
        .and_then(Value::as_bool)
    {
        metadata.insert("supportsThinking".into(), json!(supports));
    }
    if let Some(gen_cfg) = model.and_then(|m| m.get("generationConfig"))
        && let Some(thinking) = gen_cfg.get("thinkingConfig")
    {
        metadata
            .entry("supportsThinking".into())
            .or_insert_with(|| json!(true));
        if let Some(min_budget) = thinking
            .get("minThinkingBudget")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
        {
            metadata.insert("minThinkingBudget".into(), json!(min_budget));
        }
        if let Some(level) = thinking.get("thinkingLevel")
            && let Some(level_num) = thinking_level_to_i32(level)
        {
            metadata.insert("thinkingLevel".into(), json!(level_num));
        } else if let Some(budget) = thinking.get("thinkingBudget").and_then(Value::as_i64) {
            metadata.insert("thinkingBudget".into(), json!(budget));
        }
    }
    metadata
}

fn thinking_level_to_i32(value: &Value) -> Option<i32> {
    match value {
        Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()),
        Value::String(s) => match s.as_str() {
            "THINKING_LEVEL_UNSPECIFIED" => Some(0),
            "LOW" => Some(1),
            "MEDIUM" => Some(2),
            "HIGH" => Some(3),
            "MINIMAL" => Some(4),
            "EXTRA_HIGH" => Some(5),
            // 与 wire.rs aiplatform.master ThinkingLevel 内部编码一致（6=MAX, 7=XHIGH），确保 round-trip。
            "MAX" => Some(6),
            "XHIGH" => Some(7),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_flat_aicode_request_with_mutually_exclusive_thinking() {
        let body = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "systemInstruction": {"role": "user", "parts": [{"text": "sys"}]},
            "generationConfig": {
                "maxOutputTokens": 65536,
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingLevel": "MEDIUM",
                    "thinkingBudget": 4096
                }
            },
            "sessionId": "-123"
        });
        let labels =
            json!({"request_id": "traj-0", "trajectory_source": "CORTEX_TRAJECTORY_SOURCE_CLI"});
        let req = build_request_body(
            &body,
            "gemini-3.8-flash-medium",
            &labels,
            Some("g1-ultra-tier"),
        );
        assert_eq!(
            req["aicode"],
            json!({"experience": "gemini-3.8-flash-medium"})
        );
        assert_eq!(req["entitlement"], json!({"userTier": "g1-ultra-tier"}));
        assert_eq!(req["labels"], labels);
        assert_eq!(req["sessionId"], "-123");
        assert_eq!(
            req["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "MEDIUM"})
        );
        assert_eq!(req["generationConfig"]["responseMimeType"], "");
        assert!(req.get("project").is_none());
        assert!(req.get("request").is_none());
    }

    #[test]
    fn parses_fetch_config_flags_and_discovers_experiences() {
        let cfg = json!({
            "experimentConfig": {
                "experimentFlags": [
                    {"name": "shadow-call-aicode-mendel", "boolValue": true},
                    {"name": "enable-inference-traffic-migration", "boolValue": true}
                ]
            },
            "availableExperiences": [
                {
                    "name": "gemini-3.8-flash-medium",
                    "model": {
                        "modelId": "gemini-3.8-flash",
                        "displayName": "Gemini 3.8 Flash (Medium)",
                        "inputTokenLimit": 1048576,
                        "outputTokenLimit": 65536,
                        "supportedFeatures": ["IMAGE_INPUT", "PDF_INPUT"],
                        "generationConfig": {"thinkingConfig": {"thinkingLevel": "MEDIUM"}}
                    }
                },
                {
                    "name": "gemini-3.8-flash-high",
                    "model": {
                        "modelId": "gemini-3.8-flash",
                        "displayName": "Gemini 3.8 Flash (High)",
                        "inputTokenLimit": 1048576,
                        "outputTokenLimit": 65536,
                        "generationConfig": {"thinkingConfig": {"thinkingLevel": "HIGH"}}
                    }
                }
            ],
            "agySurfaceConfig": {
                "agentExperiences": {
                    "experienceNames": ["gemini-3.8-flash-medium", "gemini-3.8-flash-high"],
                    "defaultExperienceName": "gemini-3.8-flash-medium"
                }
            }
        });
        let parsed = parse_config(&cfg);
        assert!(parsed.migration_enabled);
        assert_eq!(
            parsed
                .experience_map
                .get("gemini-3.8-flash-medium")
                .map(String::as_str),
            Some("gemini-3.8-flash-medium")
        );
        let discovered = discover_from_config(&cfg, crate::CHANNEL).unwrap();
        assert_eq!(discovered.models.len(), 1);
        let model = &discovered.models[0];
        assert_eq!(model.id, "gemini-3.8-flash");
        assert_eq!(model.display_name, "Gemini 3.8 Flash");
        assert_eq!(model.selector.as_deref(), Some("gemini-3.8-flash-medium"));
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["medium", "high"])
        );
        // 1_048_576 - max(65_536, 40_000) = 983_040 → capped at agy's 256_000 compaction threshold.
        assert_eq!(model.metadata["limit"], json!({"context": 256_000}));
    }

    #[test]
    fn business_selects_enabled_default_with_client_enum_not_base_model() {
        let cfg = json!({
            "availableExperiences": [
                {"name":"flash-medium","model":{}},
                {"name":"flash-high","model":{"baseModelId":"opaque"},
                 "surfaceConfig":{"clientModelEnumName":"MODEL_PLACEHOLDER_M669"}},
                {"name":"flash-low","model":{},"surfaceConfig":{"disabled":true}},
                {"name":"flash-orchestrator","model":{}}
            ],
            "agySurfaceConfig":{"agentExperiences":{
                "experienceNames":["flash-medium","flash-high","flash-low","flash-orchestrator"],
                "defaultExperience":"flash-high"
            }}
        });
        let response = discover_from_config(&cfg, crate::BUSINESS_CHANNEL).unwrap();
        assert_eq!(response.models.len(), 1);
        let model = &response.models[0];
        assert_eq!(model.selector.as_deref(), Some("flash-high"));
        assert_eq!(
            model.metadata["reasoning_efforts"],
            json!(["medium", "high"])
        );
        let selection = selector::resolve(&model.metadata[selector::EXTENSION_KEY], None).unwrap();
        assert_eq!(selection.model_enum, Some("model_placeholder_m669"));
    }

    #[test]
    fn business_tool_only_groups_do_not_grant_inference() {
        let cfg = json!({
            "availableExperiences":[
                {"name":"draw","model":{}},
                {"name":"web","model":{}},
                {"name":"internal","model":{}},
                {"name":"hidden","model":{},"surfaceConfig":{"disabled":true}}
            ],
            "agySurfaceConfig":{
                "imageGenerationExperiences":{"experienceNames":["draw","hidden"]},
                "webSearchExperiences":{"defaultExperience":"web"}
            }
        });
        let response = discover_from_config(&cfg, crate::BUSINESS_CHANNEL).unwrap();
        assert_eq!(response.models.len(), 2);
        let image = response.models.iter().find(|m| m.id == "draw").unwrap();
        assert_eq!(image.capabilities, ["media_image"]);
        let search = response.models.iter().find(|m| m.id == "web").unwrap();
        assert_eq!(search.capabilities, ["search"]);
        assert_eq!(search.metadata["antigravity_search"]["model_id"], "web");
    }

    #[test]
    fn business_probe_rejects_malformed_experiences_and_groups() {
        for cfg in [
            json!({}),
            json!({"availableExperiences":[],"agySurfaceConfig":{"agentExperiences":{"experienceNames":"bad"}}}),
            json!({"availableExperiences":[{"name":"bad","model":null}],
                   "agySurfaceConfig":{"agentExperiences":{"experienceNames":["bad"]}}}),
        ] {
            assert!(!valid_business_config(&cfg));
        }
    }

    #[test]
    fn discover_from_config_passes_through_provider_and_thinking_metadata() {
        let cfg = json!({
            "availableExperiences": [
                {
                    "name": "claude-opus-5-5-high",
                    "model": {
                        "modelId": "claude-opus-5-5",
                        "displayName": "Claude Opus 5.5 (High)",
                        "apiProvider": 26,
                        "modelProvider": 3,
                        "outputTokenLimit": 64000,
                        "generationConfig": {
                            "thinkingConfig": {
                                "thinkingLevel": 3,
                                "minThinkingBudget": 1024
                            }
                        }
                    }
                },
                {
                    "name": "plain-no-think",
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "modelProvider": "MODEL_PROVIDER_GOOGLE",
                    "model": {
                        "displayName": "Plain No Think",
                        "supportsThinking": false
                    }
                }
            ],
            "agySurfaceConfig": {
                "agentExperiences": {
                    "experienceNames": ["claude-opus-5-5-high", "plain-no-think"]
                }
            }
        });
        let discovered = discover_from_config(&cfg, crate::CHANNEL).unwrap();
        let opus = discovered
            .models
            .iter()
            .find(|m| m.id == "claude-opus-5-5")
            .unwrap();
        let opus_variant = &opus.metadata[selector::EXTENSION_KEY]["variants"][0]["metadata"];
        assert_eq!(opus_variant["apiProvider"], json!(26));
        assert_eq!(opus_variant["modelProvider"], json!(3));
        assert_eq!(opus_variant["supportsThinking"], json!(true));
        assert_eq!(opus_variant["thinkingLevel"], json!(3));
        assert_eq!(opus_variant["minThinkingBudget"], json!(1024));

        let plain = discovered
            .models
            .iter()
            .find(|m| m.id == "plain-no-think")
            .unwrap();
        let plain_variant = &plain.metadata[selector::EXTENSION_KEY]["variants"][0]["metadata"];
        assert_eq!(
            plain_variant["apiProvider"],
            json!("API_PROVIDER_GOOGLE_GEMINI")
        );
        assert_eq!(
            plain_variant["modelProvider"],
            json!("MODEL_PROVIDER_GOOGLE")
        );
        assert_eq!(plain_variant["supportsThinking"], json!(false));
    }

    #[test]
    fn detects_scope_insufficient_and_tier_not_entitled_errors() {
        let scope_body = br#"{"error":{"code":403,"message":"Request had insufficient authentication scopes.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#;
        assert!(is_insufficient_scope(403, scope_body));
        assert!(!is_insufficient_scope(401, scope_body));

        let tier_body = br#"{"error":{"code":403,"message":"User tier not entitled","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"USER_TIER_NOT_ENTITLED","metadata":{"resolved_tier":"g1-ultra-tier"}}]}}"#;
        assert_eq!(
            extract_resolved_tier(403, tier_body).as_deref(),
            Some("g1-ultra-tier")
        );
        assert!(!is_insufficient_scope(403, tier_body));
    }

    #[test]
    fn filters_orchestrator_experiences_from_aicode_config() {
        let cfg = json!({
            "availableExperiences": [
                {
                    "name": "gemini-pro-orchestrator",
                    "model": {
                        "modelId": "gemini-4-carbon",
                        "displayName": "Orchestrator"
                    }
                },
                {
                    "name": "gemini-pro-orchestrator-neon",
                    "model": {
                        "modelId": "gemini-pro-orchestrator-neon",
                        "displayName": "Orchestrator (Neon)"
                    }
                },
                {
                    "name": "gemini-pro-coordinator",
                    "model": {
                        "modelId": "gemini-pro-coordinator",
                        "displayName": "Coordinator"
                    }
                },
                {
                    "name": "gemini-flash-worker-agy",
                    "model": {
                        "modelId": "gemini-4-hydrogen",
                        "displayName": "Gemini 4 Hydrogen (Orchestrator)"
                    }
                },
                {
                    "name": "exp-plan-exec",
                    "model": {
                        "modelId": "gemini-4-experimental",
                        "displayName": "Gemini Experimental"
                    },
                    "surfaceConfig": {
                        "modelExperiments": {
                            "plan-execute-config": {
                                "stringValue": "{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"
                            }
                        }
                    }
                },
                {
                    "name": "gemini-4-carbon-high",
                    "model": {
                        "modelId": "gemini-4-carbon",
                        "displayName": "Gemini 4 Carbon (High)"
                    }
                },
                {
                    "name": "gemini-3.8-flash-medium",
                    "model": {
                        "modelId": "gemini-3.8-flash",
                        "displayName": "Gemini 3.8 Flash (Medium)"
                    }
                }
            ],
            "agySurfaceConfig": {
                "agentExperiences": {
                    "experienceNames": [
                        "gemini-pro-orchestrator",
                        "gemini-pro-orchestrator-neon",
                        "gemini-flash-worker-agy",
                        "exp-plan-exec",
                        "gemini-4-carbon-high",
                        "gemini-3.8-flash-medium"
                    ],
                    "defaultExperienceName": "gemini-pro-orchestrator"
                },
                "imageGenerationExperiences": {
                    "experienceNames": ["gemini-pro-orchestrator"]
                },
                "webSearchExperiences": {
                    "experienceNames": ["gemini-pro-coordinator"]
                }
            }
        });

        let parsed = parse_config(&cfg);
        assert!(
            !parsed
                .experience_map
                .contains_key("gemini-pro-orchestrator")
        );
        assert!(!parsed.experience_map.contains_key("exp-plan-exec"));
        assert_eq!(
            parsed
                .experience_map
                .get("gemini-4-carbon")
                .map(String::as_str),
            Some("gemini-4-carbon-high")
        );

        let discovered = discover_from_config(&cfg, crate::CHANNEL).unwrap();
        let ids: Vec<&str> = discovered.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gemini-3.8-flash", "gemini-4-carbon"]);
    }

    #[test]
    fn discover_from_config_lifts_limit_context_from_surface_model_experiments() {
        let cfg = json!({
            "availableExperiences": [
                {
                    "name": "claude-opus-5-5-high",
                    "model": {
                        "modelId": "claude-opus-5-5",
                        "displayName": "Claude Opus 5.5 (High)",
                        "inputTokenLimit": 1000000,
                        "outputTokenLimit": 128000
                    },
                    "surfaceConfig": {
                        "modelExperiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"256000\"}"
                            },
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER/claude-1m_840k": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"840000\"}"
                            }
                        }
                    }
                },
                {
                    "name": "gemini-3-flash",
                    "model": {
                        "modelId": "gemini-3-flash",
                        "displayName": "Gemini 3 Flash",
                        "inputTokenLimit": 1048576,
                        "outputTokenLimit": 65536
                    },
                    "surfaceConfig": {
                        "modelExperiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"128000\"}"
                            }
                        }
                    }
                }
            ],
            "agySurfaceConfig": {
                "agentExperiences": {
                    "experienceNames": ["claude-opus-5-5-high", "gemini-3-flash"]
                }
            }
        });
        let discovered = discover_from_config(&cfg, crate::CHANNEL).unwrap();
        let opus = discovered
            .models
            .iter()
            .find(|m| m.id == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.metadata["limit"], json!({"context": 840_000}));
        let flash = discovered
            .models
            .iter()
            .find(|m| m.id == "gemini-3-flash")
            .unwrap();
        assert_eq!(flash.metadata["limit"], json!({"context": 128_000}));
    }
}
