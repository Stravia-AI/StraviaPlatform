use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{
    AuthRequest, AuthResponse, AuthStep, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
};

use super::{auth_error, invalid, unsupported};

const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const SCOPE: &str = "openid profile email offline_access";
const API_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const MAX_TOKEN_BODY: usize = 512 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct AuthState {
    version: u32,
    code_verifier: String,
    state: String,
    redirect_uri: String,
    #[serde(default)]
    account_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub(super) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AuthRequest,
) -> Result<AuthResponse, PluginError> {
    match request.step {
        AuthStep::Start {
            redirect_uri,
            state,
        } => start(host, redirect_uri, state),
        AuthStep::Exchange { callback_url } => exchange(host, callback_url),
        AuthStep::ManualInput { .. } => {
            Err(unsupported("OpenAI Codex OAuth requires a callback URL"))
        }
        AuthStep::RefreshToken { refresh_token } => refresh_with_token(host, &refresh_token, None),
        AuthStep::Refresh => refresh(host, provider),
        AuthStep::Poll => Err(unsupported("OpenAI Codex OAuth is not a device-code flow")),
        AuthStep::Revoke => Err(unsupported(
            "OpenAI Codex does not expose a token revocation endpoint",
        )),
    }
}

fn start(
    host: &GuestHost,
    redirect_uri: String,
    state: String,
) -> Result<AuthResponse, PluginError> {
    if redirect_uri.trim().is_empty() || state.trim().is_empty() {
        return Err(invalid("OAuth start requires a redirect URI and state"));
    }
    let code_verifier = generate_verifier();
    let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(code_verifier.as_bytes()));
    let auth_state = AuthState {
        version: 1,
        code_verifier,
        state: state.clone(),
        redirect_uri: redirect_uri.clone(),
        account_id: None,
    };
    host.write_private_state(
        &serde_json::to_vec(&auth_state)
            .map_err(|_| invalid("OAuth state could not be encoded"))?,
    )?;
    let url = build_url(
        AUTHORIZE_URL,
        &[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", &redirect_uri),
            ("scope", SCOPE),
            ("code_challenge", &code_challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
        ],
    );
    Ok(AuthResponse::Authorization {
        url,
        user_code: None,
        verification_uri: Some("https://auth.openai.com".into()),
        interval_seconds: None,
        state: None,
    })
}

fn exchange(host: &GuestHost, callback_url: String) -> Result<AuthResponse, PluginError> {
    let mut state = read_state(host)?;
    let callback = parse_callback(&callback_url)?;
    if callback.get("state").map(String::as_str) != Some(state.state.as_str()) {
        return Err(auth_error("OpenAI OAuth callback state mismatch"));
    }
    if let Some(error) = callback.get("error") {
        let detail = callback.get("error_description").unwrap_or(error);
        return Err(auth_error(format!("OpenAI OAuth was rejected: {detail}")));
    }
    let code = callback
        .get("code")
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| auth_error("OpenAI OAuth callback omitted authorization code"))?;
    let form = encode_form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &state.redirect_uri),
        ("client_id", CLIENT_ID),
        ("code_verifier", &state.code_verifier),
    ]);
    let token = token_request(host, form)?;
    let response = credentials_response(token, None)?;
    if let AuthResponse::Credentials { values, .. } = &response {
        state.account_id = values
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        host.write_private_state(
            &serde_json::to_vec(&state)
                .map_err(|_| invalid("OAuth binding could not be encoded"))?,
        )?;
    }
    Ok(response)
}

fn refresh(host: &GuestHost, provider: &ProviderSnapshot) -> Result<AuthResponse, PluginError> {
    let refresh_token = provider
        .credentials
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| auth_error("OpenAI OAuth refresh token is missing"))?;
    refresh_with_token(host, refresh_token, Some(&provider.credentials))
}

fn refresh_with_token(
    host: &GuestHost,
    refresh_token: &str,
    previous: Option<&BTreeMap<String, Value>>,
) -> Result<AuthResponse, PluginError> {
    let refresh_token = refresh_token.trim();
    if refresh_token.is_empty() || refresh_token.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(invalid(
            "OpenAI OAuth refresh token is missing or malformed",
        ));
    }
    let form = encode_form(&[
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("refresh_token", refresh_token),
        ("scope", SCOPE),
    ]);
    let mut response = credentials_response(token_request(host, form)?, Some(refresh_token))?;
    if let (Some(previous), AuthResponse::Credentials { values, .. }) = (previous, &mut response) {
        inherit_id_token(values, previous);
    }
    Ok(response)
}

/// 刷新结果会整体替换已保存凭据，而刷新响应不保证重发 `id_token`；
/// 缺失时沿用旧值，额度页的账号标识才不会在首次刷新后消失。
fn inherit_id_token(values: &mut BTreeMap<String, Value>, previous: &BTreeMap<String, Value>) {
    let readable = |value: &&Value| value.as_str().is_some_and(|token| !token.trim().is_empty());
    let Some(raw) = values.get_mut("raw").and_then(Value::as_object_mut) else {
        return;
    };
    if raw.get("id_token").filter(readable).is_some() {
        return;
    }
    if let Some(token) = previous
        .get("raw")
        .and_then(|raw| raw.get("id_token"))
        .filter(readable)
    {
        raw.insert("id_token".into(), token.clone());
    }
}

fn token_request(host: &GuestHost, form: String) -> Result<TokenResponse, PluginError> {
    // 授权域不使用 ChatGPT 的 Provider Cookie Jar；新连接尚无 Provider scope。
    let mut options = stravia_vendor_sdk::net::Options::new();
    options
        .shape("plugin:codex-http")
        .map_err(|e| invalid(e.to_string()))?;
    options
        .response_decoding(&[
            stravia_vendor_sdk::net::Coding::Zstd,
            stravia_vendor_sdk::net::Coding::Gzip,
        ])
        .map_err(|e| invalid(e.to_string()))?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: TOKEN_URL.into(),
            headers: crate::codex::fields(vec![
                (
                    "content-type".into(),
                    "application/x-www-form-urlencoded".into(),
                ),
                ("accept".into(), "application/json".into()),
                ("user-agent".into(), crate::codex::user_agent()),
                ("accept-encoding".into(), "zstd,gzip".into()),
            ]),
            body: form.into_bytes(),
        },
        &options,
    )?;
    let status = response.status()?;
    let headers = response.headers()?;
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_TOKEN_BODY)?;
    if !(200..300).contains(&status) {
        return Err(stravia_vendor_common::common::oauth_token_error(
            status, &headers, &body,
        ));
    }
    serde_json::from_slice(&body).map_err(|_| {
        stravia_vendor_common::common::plugin_error(
            ErrorKind::upstream_unknown(),
            "OpenAI token response is invalid",
        )
    })
}

fn credentials_response(
    token: TokenResponse,
    fallback_refresh_token: Option<&str>,
) -> Result<AuthResponse, PluginError> {
    let raw = serde_json::to_value(&token).map_err(|_| {
        stravia_vendor_common::common::plugin_error(
            ErrorKind::upstream_unknown(),
            "OpenAI token response could not be preserved",
        )
    })?;
    let access_token = token
        .access_token
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            stravia_vendor_common::common::plugin_error(
                ErrorKind::upstream_unknown(),
                "OpenAI token response omitted access_token",
            )
        })?;
    let mut values = BTreeMap::new();
    if let Some(account_id) = account_id_from_jwt(&access_token) {
        values.insert("account_id".into(), Value::String(account_id));
    }
    values.insert("access_token".into(), Value::String(access_token));
    if let Some(refresh_token) = token
        .refresh_token
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| fallback_refresh_token.map(str::to_owned))
    {
        values.insert("refresh_token".into(), Value::String(refresh_token));
    }
    values.insert("resource_url".into(), Value::String(API_BASE_URL.into()));
    values.insert(
        "scopes".into(),
        Value::Array(
            token
                .scope
                .unwrap_or_default()
                .split_whitespace()
                .map(|scope| Value::String(scope.into()))
                .collect(),
        ),
    );
    values.insert("raw".into(), raw);
    let expires_at_unix_ms = token
        .expires_in
        .map(|seconds| unix_millis().saturating_add(seconds.max(1).saturating_mul(1000)));
    Ok(AuthResponse::Credentials {
        values,
        expires_at_unix_ms,
    })
}

fn read_state(host: &GuestHost) -> Result<AuthState, PluginError> {
    let bytes = host
        .read_private_state()?
        .ok_or_else(|| auth_error("OpenAI OAuth session state is missing"))?;
    let state: AuthState = serde_json::from_slice(&bytes)
        .map_err(|_| auth_error("OpenAI OAuth session state is invalid"))?;
    if state.version != 1 {
        return Err(auth_error(
            "OpenAI OAuth session state version is unsupported",
        ));
    }
    Ok(state)
}

pub(super) fn generate_verifier() -> String {
    format!(
        "{}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple(),
    )
}

pub(crate) fn account_id_from_jwt(token: &str) -> Option<String> {
    jwt_auth_claim(token, "chatgpt_account_id")
}

pub(crate) fn plan_type_from_jwt(token: &str) -> Option<String> {
    jwt_auth_claim(token, "chatgpt_plan_type").map(|plan| plan.to_ascii_lowercase())
}

/// Resolves the normalized ChatGPT plan from OAuth JWT claims (`access_token`
/// first so a fresh access token overrides a stale `id_token`, then top-level
/// `id_token` and persisted `raw.id_token`).
pub(crate) fn provider_plan_type(provider: &ProviderSnapshot) -> Option<String> {
    [
        provider.credentials.get("access_token"),
        provider.credentials.get("id_token"),
        provider
            .credentials
            .get("raw")
            .and_then(|raw| raw.get("id_token")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find_map(plan_type_from_jwt)
}

pub(crate) fn is_free_plan(provider: &ProviderSnapshot) -> bool {
    provider_plan_type(provider).as_deref() == Some("free")
}

/// Codex CLI gates built-in `gpt-image-2` behind a non-Free ChatGPT plan;
/// require an explicit non-`free` plan claim before advertising the model.
pub(crate) fn supports_builtin_image_model(provider: &ProviderSnapshot) -> bool {
    provider_plan_type(provider).is_some_and(|plan| plan != "free")
}

fn jwt_auth_claim(token: &str, claim: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let nested_pointer = format!("/https:~1~1api.openai.com~1auth/{claim}");
    let flat_key = format!("https://api.openai.com/auth.{claim}");
    claims
        .pointer(&nested_pointer)
        .or_else(|| claims.get(&flat_key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn build_url(base: &str, params: &[(&str, &str)]) -> String {
    format!(
        "{base}?{}",
        params
            .iter()
            .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&")
    )
}

fn encode_form(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_callback(url: &str) -> Result<BTreeMap<String, String>, PluginError> {
    let raw = url.trim();
    if raw.is_empty() || !raw.contains("://") {
        return Err(invalid("OAuth callback must be an absolute URL"));
    }
    let mut values = BTreeMap::new();
    for section in [
        raw.split_once('?')
            .map(|(_, value)| value.split('#').next().unwrap_or(value)),
        raw.split_once('#').map(|(_, value)| value),
    ]
    .into_iter()
    .flatten()
    {
        for pair in section.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            values
                .entry(percent_decode(key)?)
                .or_insert(percent_decode(value)?);
        }
    }
    Ok(values)
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn percent_decode(value: &str) -> Result<String, PluginError> {
    let mut bytes = Vec::with_capacity(value.len());
    let raw = value.as_bytes();
    let mut index = 0;
    while index < raw.len() {
        match raw[index] {
            b'+' => {
                bytes.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < raw.len() => {
                let hex = std::str::from_utf8(&raw[index + 1..index + 3])
                    .ok()
                    .and_then(|value| u8::from_str_radix(value, 16).ok())
                    .ok_or_else(|| invalid("OAuth callback contains invalid percent encoding"))?;
                bytes.push(hex);
                index += 3;
            }
            b'%' => return Err(invalid("OAuth callback contains invalid percent encoding")),
            byte => {
                bytes.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(bytes).map_err(|_| invalid("OAuth callback is not UTF-8"))
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn refreshed_values(token: Value) -> BTreeMap<String, Value> {
        let AuthResponse::Credentials { values, .. } =
            credentials_response(serde_json::from_value(token).unwrap(), Some("old")).unwrap()
        else {
            panic!("expected credentials");
        };
        values
    }

    #[test]
    fn refresh_keeps_the_saved_id_token_only_when_the_response_has_none() {
        let previous = BTreeMap::from([("raw".to_owned(), json!({"id_token": "old.jwt.sig"}))]);
        for token in [
            json!({"access_token": "new"}),
            json!({"access_token": "new", "id_token": " "}),
        ] {
            let mut values = refreshed_values(token);
            inherit_id_token(&mut values, &previous);
            assert_eq!(values["raw"]["id_token"], "old.jwt.sig");
        }
        let mut values =
            refreshed_values(json!({"access_token": "new", "id_token": "new.jwt.sig"}));
        inherit_id_token(&mut values, &previous);
        assert_eq!(values["raw"]["id_token"], "new.jwt.sig");
        let mut values = refreshed_values(json!({"access_token": "new"}));
        inherit_id_token(&mut values, &BTreeMap::new());
        assert!(values["raw"].get("id_token").is_none());
    }

    #[test]
    fn refresh_conversion_preserves_credentials_and_rejects_malformed_upstream() {
        for refresh in [Value::Null, Value::String(" \t".into())] {
            let token = serde_json::from_value(serde_json::json!({
                "access_token": "new", "refresh_token": refresh
            }))
            .unwrap();
            let AuthResponse::Credentials { values, .. } =
                credentials_response(token, Some("old")).unwrap()
            else {
                panic!("expected credentials");
            };
            assert_eq!(values["refresh_token"], "old");
        }
        let token = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!matches!(
            credentials_response(token, Some("old")).unwrap_err().kind,
            ErrorKind::Auth
        ));
    }

    fn jwt_with_plan(plan: Option<&str>) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let auth = match plan {
            Some(plan) => json!({
                "chatgpt_account_id": "acc-1",
                "chatgpt_plan_type": plan,
            }),
            None => json!({"chatgpt_account_id": "acc-1"}),
        };
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&json!({"https://api.openai.com/auth": auth})).unwrap());
        format!("{header}.{payload}.sig")
    }

    fn snapshot_with_tokens(access: &str, id: Option<&str>) -> ProviderSnapshot {
        let mut credentials = BTreeMap::from([("access_token".to_owned(), json!(access))]);
        if let Some(id) = id {
            credentials.insert("id_token".to_owned(), json!(id));
        }
        ProviderSnapshot {
            provider_id: "openai-codex".into(),
            channel: "codex".into(),
            protocol: "open-responses/2026-04-24".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            model: None,
            model_metadata: None,
            credentials,
            options: BTreeMap::new(),
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn plan_type_gates_builtin_image_model_for_free_and_unknown_accounts() {
        let free = snapshot_with_tokens(&jwt_with_plan(Some("free")), None);
        assert!(is_free_plan(&free));
        assert!(!supports_builtin_image_model(&free));

        for paid in [
            "go",
            "plus",
            "pro",
            "team",
            "business",
            "enterprise",
            "edu",
            "Pro",
        ] {
            let provider = snapshot_with_tokens(&jwt_with_plan(Some(paid)), None);
            assert!(!is_free_plan(&provider), "{paid}");
            assert!(supports_builtin_image_model(&provider), "{paid}");
        }

        // Fresh access_token overrides a stale free id_token.
        let upgraded = snapshot_with_tokens(
            &jwt_with_plan(Some("pro")),
            Some(&jwt_with_plan(Some("free"))),
        );
        assert!(!is_free_plan(&upgraded));
        assert!(supports_builtin_image_model(&upgraded));

        // Falls back to id_token when access_token lacks chatgpt_plan_type.
        let id_only =
            snapshot_with_tokens(&jwt_with_plan(None), Some(&jwt_with_plan(Some("free"))));
        assert!(is_free_plan(&id_only));
        assert!(!supports_builtin_image_model(&id_only));

        // Falls back to persisted raw.id_token (runtime OAuth bundle layout).
        let mut raw_team = snapshot_with_tokens(&jwt_with_plan(None), None);
        raw_team.credentials.insert(
            "raw".to_owned(),
            json!({"id_token": jwt_with_plan(Some("team"))}),
        );
        assert!(!is_free_plan(&raw_team));
        assert!(supports_builtin_image_model(&raw_team));

        let mut raw_free = snapshot_with_tokens("opaque-token", None);
        raw_free.credentials.insert(
            "raw".to_owned(),
            json!({"id_token": jwt_with_plan(Some("free"))}),
        );
        assert!(is_free_plan(&raw_free));
        assert!(!supports_builtin_image_model(&raw_free));

        // Fresh access_token still overrides a stale raw.id_token.
        let mut upgraded_raw = snapshot_with_tokens(&jwt_with_plan(Some("team")), None);
        upgraded_raw.credentials.insert(
            "raw".to_owned(),
            json!({"id_token": jwt_with_plan(Some("free"))}),
        );
        assert!(!is_free_plan(&upgraded_raw));
        assert!(supports_builtin_image_model(&upgraded_raw));

        // Missing or opaque plan claim fails closed for built-in image advertisement.
        for opaque in [
            snapshot_with_tokens("opaque-token", None),
            snapshot_with_tokens(&jwt_with_plan(None), None),
        ] {
            assert!(!is_free_plan(&opaque));
            assert!(!supports_builtin_image_model(&opaque));
        }
    }
}
