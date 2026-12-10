//! Google AI Ultra OAuth 2.0 + PKCE + DPoP (RFC 9449) authentication,
//! aligned with OpenCode 2.5.1 (`packages/core/src/plugin/provider/google-ai-plan.ts`).

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stravia_vendor_common::common::{oauth_token_error, plugin_error};
use stravia_vendor_sdk::net::{Coding, Fields, HttpVersion, Options, Request};
use stravia_vendor_sdk::{
    AuthRequest, AuthResponse, AuthStep, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
    read_http_body,
};

use crate::dpop::DpopJwk;

// Public Google allowlisted Desktop-app OAuth client from OpenCode 2.5.1 (`google-ai-plan.ts`).
// Desktop client secrets are not confidential (RFC 8252), but Google's /token endpoint requires it.
const CLIENT_ID: &str = "680186431664-n77kagmc2shlutibutg718vdv027dpl1.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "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";
const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const QUOTA_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
const SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
const DEFAULT_MANUAL_REDIRECT_URI: &str = "http://127.0.0.1:41923/oauth2callback";
const MAX_AUTH_BODY: usize = 512 * 1024;
const MAX_DPOP_RETRIES: usize = 2;

// Google attributes traffic by a plain `<harness>/<semver>` User-Agent (`google-ai-plan.ts`).
pub(crate) const OPENCODE_USER_AGENT: &str = "opencode/2.5.1";

#[derive(Serialize, Deserialize)]
struct UltraAuthSession {
    version: u32,
    state: String,
    verifier: String,
    nonce: String,
    redirect_uri: String,
    dpop_key: DpopJwk,
    provider_id: String,
    channel: String,
}

pub(crate) fn http_start(
    host: &GuestHost,
    request: Request,
) -> Result<stravia_vendor_sdk::HttpResponse, PluginError> {
    let mut options = Options::new();
    options
        .shape("plugin:opencode-google-ai-ultra")
        .expect("valid opencode-google-ai-ultra shape");
    options
        .http_version(HttpVersion::Http1)
        .expect("valid HTTP version");
    options
        .response_decoding(&[Coding::Gzip, Coding::Deflate, Coding::Br, Coding::Zstd])
        .expect("valid response codings");
    host.http_start(request, &options)
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AuthRequest,
) -> Result<AuthResponse, PluginError> {
    match request.step {
        AuthStep::Start {
            redirect_uri,
            state,
        } => start(host, provider, Some(redirect_uri), Some(state)),
        AuthStep::Exchange { callback_url } => {
            let session = load_session(host, provider)?;
            exchange_callback(host, session, &callback_url)
        }
        AuthStep::ManualInput { value } => {
            let session = load_session(host, provider)?;
            exchange_callback(host, session, value.trim())
        }
        AuthStep::Refresh => refresh(host, provider),
        AuthStep::RefreshToken { refresh_token } => import_or_refresh_token(host, &refresh_token),
        AuthStep::Revoke => revoke(host, provider),
        AuthStep::Poll => Err(plugin_error(
            ErrorKind::Unsupported,
            "Google AI Ultra OAuth does not support polling",
        )),
    }
}

fn auth_err(message: impl Into<String>) -> PluginError {
    plugin_error(ErrorKind::Auth, message)
}

fn invalid_err(message: impl Into<String>) -> PluginError {
    plugin_error(ErrorKind::Invalid, message)
}

fn start(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    redirect_uri: Option<String>,
    state: Option<String>,
) -> Result<AuthResponse, PluginError> {
    let redirect_uri = redirect_uri
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MANUAL_REDIRECT_URI.to_owned());
    let state = state
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(random_b64url_32);
    let verifier = random_b64url_32();
    let nonce = random_b64url_32();
    let dpop_key = DpopJwk::generate();

    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut authorize = url::Url::parse(AUTHORIZE_URL)
        .map_err(|_| invalid_err("OAuth authorization endpoint is invalid"))?;
    authorize.query_pairs_mut().extend_pairs([
        ("client_id", CLIENT_ID),
        ("redirect_uri", redirect_uri.as_str()),
        ("response_type", "code"),
        ("scope", SCOPES),
        ("access_type", "offline"),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("state", state.as_str()),
        ("nonce", nonce.as_str()),
    ]);

    let session = UltraAuthSession {
        version: 1,
        state: state.clone(),
        verifier,
        nonce,
        redirect_uri,
        dpop_key,
        provider_id: provider.provider_id.clone(),
        channel: provider.channel.clone(),
    };
    save_session(host, &session)?;

    Ok(AuthResponse::Authorization {
        url: authorize.into(),
        user_code: None,
        verification_uri: Some("https://accounts.google.com".into()),
        interval_seconds: None,
        state: Some(state),
    })
}

fn exchange_callback(
    host: &GuestHost,
    session: UltraAuthSession,
    callback_url: &str,
) -> Result<AuthResponse, PluginError> {
    let params = parse_callback_params(callback_url)?;
    if let Some(err) = params.get("error") {
        let detail = params
            .get("error_description")
            .map(|desc| format!("{err}: {desc}"))
            .unwrap_or_else(|| err.clone());
        return Err(auth_err(format!("Google OAuth login failed ({detail})")));
    }
    if params.get("state") != Some(&session.state) {
        return Err(auth_err("Google OAuth callback state mismatch"));
    }
    let code = params
        .get("code")
        .map(String::as_str)
        .filter(|value| !value.is_empty() && !value.bytes().any(|b| b.is_ascii_control()))
        .ok_or_else(|| auth_err("Google OAuth callback omitted authorization code"))?;

    // Per OpenCode 2.5.1: code-exchange DPoP proof uses SHA-256(code) as `jti`
    // and is not retried since an authorization code is single-use.
    let code_jti = URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()));
    let (token, dpop_nonce) = token_request_with_dpop(
        host,
        &session.dpop_key,
        Some(code_jti.as_str()),
        None,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", session.verifier.as_str()),
            ("redirect_uri", session.redirect_uri.as_str()),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ],
    )?;

    ensure_quota_scope(&token)?;

    let mut values = BTreeMap::new();
    let id_token = token
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or_else(|| auth_err("Google OAuth token response omitted id_token"))?;
    let claims = validate_id_token(id_token, &session.nonce)?;
    if let Some(sub) = claims.get("sub").and_then(Value::as_str) {
        values.insert("account_id".into(), json!(sub));
    }
    if let Some(email) = claims.get("email").and_then(Value::as_str) {
        values.insert("email".into(), json!(email));
    }
    if let Some(name) = claims.get("name").and_then(Value::as_str) {
        values.insert("name".into(), json!(name));
    }

    let refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| auth_err("Google OAuth token response omitted refresh_token"))?
        .to_owned();
    values.insert("refresh_token".into(), json!(refresh_token.as_str()));

    // Google's guidance (matching OpenCode `google-ai-plan.ts`): refresh once right away
    // after sign-in so a bad DPoP key or proof fails immediately instead of an hour later.
    let (refreshed, refreshed_nonce) = token_request_with_dpop(
        host,
        &session.dpop_key,
        None,
        dpop_nonce.as_deref(),
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ],
    )?;

    let (values, expires_at_unix_ms) = build_credential_values(
        &refreshed,
        values,
        &session.dpop_key,
        refreshed_nonce.as_deref().or(dpop_nonce.as_deref()),
        false,
    )?;

    Ok(AuthResponse::Credentials {
        values,
        expires_at_unix_ms,
    })
}

fn refresh(host: &GuestHost, provider: &ProviderSnapshot) -> Result<AuthResponse, PluginError> {
    let refresh_token = crate::client::credential(provider, "refresh_token")
        .or_else(|| crate::client::credential(provider, "refresh"))
        .ok_or_else(|| {
            auth_err("Google AI Ultra refresh token is missing; authorize this account again")
        })?;
    let dpop_key = extract_dpop_key(&provider.credentials)?;
    let existing_nonce = crate::client::credential(provider, "dpop_nonce");

    let (token, next_nonce) = token_request_with_dpop(
        host,
        &dpop_key,
        None,
        existing_nonce,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ],
    )?;

    let mut previous = provider.credentials.clone();
    previous.insert("refresh_token".into(), json!(refresh_token));
    let (values, expires_at_unix_ms) = build_credential_values(
        &token,
        previous,
        &dpop_key,
        next_nonce.as_deref().or(existing_nonce),
        false,
    )?;

    Ok(AuthResponse::Credentials {
        values,
        expires_at_unix_ms,
    })
}

fn revoke(host: &GuestHost, provider: &ProviderSnapshot) -> Result<AuthResponse, PluginError> {
    let Some(refresh_token) = crate::client::credential(provider, "refresh_token")
        .or_else(|| crate::client::credential(provider, "refresh"))
    else {
        return Ok(AuthResponse::Revoked);
    };

    // Per OpenCode `google-ai-plan.ts`: /revoke takes the refresh token without a DPoP proof.
    let body = form_encode(&[("token", refresh_token)][..]).into_bytes();
    let mut headers = Fields::new();
    headers.append(
        "Content-Type",
        b"application/x-www-form-urlencoded".as_slice(),
    );
    headers.append("User-Agent", OPENCODE_USER_AGENT.as_bytes());
    headers.append("Connection", b"keep-alive".as_slice());
    headers.append("Accept", b"*/*".as_slice());
    headers.slot("Host");
    headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".as_slice());
    headers.slot("Content-Length");

    let response = http_start(
        host,
        Request {
            method: "POST".into(),
            url: REVOKE_URL.into(),
            headers,
            body,
        },
    )?;
    let status = response.status()?;
    if status != 200 {
        return Err(auth_err(format!("Google revoke failed with HTTP {status}")));
    }
    Ok(AuthResponse::Revoked)
}

/// Supports importing an OpenCode `auth export` Google AI Ultra credential JSON
/// (either the exported array/object with `value.refresh` + `value.metadata.dpopKey`,
/// or a flat `{"refresh":"...","dpopKey":{...}}` object), then immediately refreshing it.
fn import_or_refresh_token(host: &GuestHost, raw: &str) -> Result<AuthResponse, PluginError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_err("Google AI Ultra credentials payload is empty"));
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|_| {
        invalid_err(
            "Google AI Ultra refresh tokens are DPoP key-bound; paste the OpenCode credential JSON containing `refresh` and `dpopKey`",
        )
    })?;
    let entry = extract_import_entry(&parsed);
    let refresh_token = entry
        .get("refresh_token")
        .or_else(|| entry.get("refresh"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.bytes().any(|b| b.is_ascii_control()))
        .ok_or_else(|| {
            invalid_err("Google AI Ultra import JSON is missing `refresh` / `refresh_token`")
        })?;
    let metadata = entry.get("metadata").and_then(Value::as_object);
    let key_value = entry
        .get("dpop_key")
        .or_else(|| entry.get("dpopKey"))
        .or_else(|| metadata.and_then(|m| m.get("dpopKey").or_else(|| m.get("dpop_key"))))
        .ok_or_else(|| {
            invalid_err("Google AI Ultra import JSON is missing `dpopKey` / `dpop_key`")
        })?;
    let dpop_key: DpopJwk = serde_json::from_value(key_value.clone())
        .map_err(|_| invalid_err("Google AI Ultra `dpopKey` is not a valid EC P-256 JWK"))?;
    dpop_key.validate().map_err(invalid_err)?;
    let initial_nonce = entry
        .get("dpop_nonce")
        .or_else(|| entry.get("dpopNonce"))
        .or_else(|| metadata.and_then(|m| m.get("dpopNonce").or_else(|| m.get("dpop_nonce"))))
        .and_then(Value::as_str);

    let (token, next_nonce) = token_request_with_dpop(
        host,
        &dpop_key,
        None,
        initial_nonce,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ],
    )?;

    let mut base = BTreeMap::new();
    base.insert("refresh_token".into(), json!(refresh_token));
    if let Some(email) = metadata
        .and_then(|m| m.get("email"))
        .or_else(|| entry.get("email"))
        .and_then(Value::as_str)
    {
        base.insert("email".into(), json!(email));
    }
    if let Some(sub) = metadata
        .and_then(|m| m.get("sub"))
        .or_else(|| entry.get("account_id"))
        .and_then(Value::as_str)
    {
        base.insert("account_id".into(), json!(sub));
    }
    let (values, expires_at_unix_ms) = build_credential_values(
        &token,
        base,
        &dpop_key,
        next_nonce.as_deref().or(initial_nonce),
        false,
    )?;
    Ok(AuthResponse::Credentials {
        values,
        expires_at_unix_ms,
    })
}

fn extract_import_entry(parsed: &Value) -> &Value {
    if let Some(items) = parsed.as_array()
        && let Some(found) = items.iter().find(|item| {
            matches!(
                item.get("integrationID").and_then(Value::as_str),
                Some("google-ai-plan")
            )
        })
    {
        return found
            .get("value")
            .filter(|v| v.is_object())
            .unwrap_or(found);
    }
    if let Some(nested) = parsed
        .get("google-ai-plan")
        .or_else(|| parsed.get("google-ai-ultra"))
        .filter(|value| value.is_object())
    {
        return nested
            .get("value")
            .filter(|v| v.is_object())
            .unwrap_or(nested);
    }
    parsed
        .get("value")
        .filter(|value| value.is_object())
        .unwrap_or(parsed)
}

fn token_request_with_dpop(
    host: &GuestHost,
    dpop_key: &DpopJwk,
    fixed_jti: Option<&str>,
    initial_nonce: Option<&str>,
    params: &[(&str, &str)],
) -> Result<(Value, Option<String>), PluginError> {
    let body = form_encode(params).into_bytes();
    let mut nonce = initial_nonce.map(str::to_owned);
    let mut iat_override: Option<i64> = None;
    let max_attempts = if fixed_jti.is_some() {
        1
    } else {
        MAX_DPOP_RETRIES + 1
    };

    for attempt in 0..max_attempts {
        let jti = match fixed_jti {
            Some(fixed) => fixed.to_owned(),
            None => random_b64url_24(),
        };
        let iat = iat_override.unwrap_or_else(now_unix_secs);
        let proof = dpop_key
            .create_proof("POST", TOKEN_URL, &jti, iat, nonce.as_deref())
            .map_err(auth_err)?;

        let mut headers = Fields::new();
        headers.append(
            "Content-Type",
            b"application/x-www-form-urlencoded".as_slice(),
        );
        headers.append("DPoP", proof.into_bytes());
        headers.append("User-Agent", OPENCODE_USER_AGENT.as_bytes());
        headers.append("Connection", b"keep-alive".as_slice());
        headers.append("Accept", b"*/*".as_slice());
        headers.slot("Host");
        headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".as_slice());
        headers.slot("Content-Length");

        let response = http_start(
            host,
            Request {
                method: "POST".into(),
                url: TOKEN_URL.into(),
                headers,
                body: body.clone(),
            },
        )?;
        let status = response.status()?;
        let resp_headers = response.headers()?;
        let bytes = read_http_body(&response, MAX_AUTH_BODY)?;

        let resp_nonce = header_ci(&resp_headers, "dpop-nonce");
        if let Some(fresh) = &resp_nonce {
            nonce = Some(fresh.clone());
        }

        if (200..300).contains(&status) {
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| auth_err("Google OAuth token response is invalid JSON"))?;
            return Ok((value, nonce));
        }

        let err_json = serde_json::from_slice::<Value>(&bytes).ok();
        let err_code = err_json
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str);

        if attempt + 1 < max_attempts {
            if err_code == Some("use_dpop_nonce")
                && let Some(fresh) = resp_nonce
            {
                nonce = Some(fresh);
                continue;
            }
            if err_code == Some("invalid_dpop_proof")
                && iat_override.is_none()
                && let Some(date_hdr) = header_ci(&resp_headers, "date")
                && let Ok(parsed) = chrono::DateTime::parse_from_rfc2822(&date_hdr)
            {
                iat_override = Some(parsed.timestamp());
                continue;
            }
        }

        return Err(oauth_token_error(status, &resp_headers, &bytes));
    }

    Err(auth_err("Google AI Ultra OAuth DPoP negotiation failed"))
}

fn ensure_quota_scope(token: &Value) -> Result<(), PluginError> {
    let granted = token
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !granted.split_whitespace().any(|scope| scope == QUOTA_SCOPE) {
        return Err(auth_err(
            "Google AI Ultra authorization did not grant the required generative-language.peruserquota scope",
        ));
    }
    Ok(())
}

fn validate_id_token(id_token: &str, expected_nonce: &str) -> Result<Value, PluginError> {
    let mut parts = id_token.split('.');
    let _header = parts
        .next()
        .ok_or_else(|| auth_err("Google OAuth id_token is malformed"))?;
    let payload_b64 = parts
        .next()
        .ok_or_else(|| auth_err("Google OAuth id_token is malformed"))?;
    let _sig = parts
        .next()
        .ok_or_else(|| auth_err("Google OAuth id_token is malformed"))?;
    if parts.next().is_some() {
        return Err(auth_err("Google OAuth id_token is malformed"));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| auth_err("Google OAuth id_token payload is invalid base64url"))?;
    let claims: Value = serde_json::from_slice(&decoded)
        .map_err(|_| auth_err("Google OAuth id_token payload is invalid JSON"))?;

    let iss = claims.get("iss").and_then(Value::as_str);
    if !matches!(
        iss,
        Some("https://accounts.google.com" | "accounts.google.com")
    ) {
        return Err(auth_err("Google OAuth id_token issuer is invalid"));
    }
    if claims.get("aud").and_then(Value::as_str) != Some(CLIENT_ID) {
        return Err(auth_err("Google OAuth id_token audience mismatch"));
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(expected_nonce) {
        return Err(auth_err("Google OAuth id_token nonce mismatch"));
    }
    if let Some(exp) = claims.get("exp").and_then(Value::as_i64)
        && exp < now_unix_secs() - 60
    {
        return Err(auth_err("Google OAuth id_token has expired"));
    }
    Ok(claims)
}

fn build_credential_values(
    token: &Value,
    mut values: BTreeMap<String, Value>,
    dpop_key: &DpopJwk,
    dpop_nonce: Option<&str>,
    require_refresh: bool,
) -> Result<(BTreeMap<String, Value>, Option<i64>), PluginError> {
    let access_token = token
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| auth_err("Google OAuth token response omitted access_token"))?;
    let refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| values.get("refresh_token").and_then(Value::as_str))
        .map(str::to_owned);
    if require_refresh && refresh_token.is_none() {
        return Err(auth_err(
            "Google OAuth token response omitted refresh_token",
        ));
    }

    let expires_in = token.get("expires_in").and_then(Value::as_i64);
    let expires_at_unix_ms = expires_in
        .filter(|secs| *secs > 0)
        .map(|secs| now_unix_ms().saturating_add(secs.saturating_mul(1000)));

    values.insert("access_token".into(), json!(access_token));
    if let Some(refresh) = refresh_token {
        values.insert("refresh_token".into(), json!(refresh));
    }
    if let Some(scope) = token.get("scope").and_then(Value::as_str) {
        values.insert("scope".into(), json!(scope));
    }
    values.insert(
        "dpop_key".into(),
        serde_json::to_value(dpop_key).expect("DpopJwk serializes"),
    );
    if let Some(nonce) = dpop_nonce.filter(|value| !value.is_empty()) {
        values.insert("dpop_nonce".into(), json!(nonce));
    }
    values.insert("token_type".into(), json!("Bearer"));
    if let Some(expires) = expires_at_unix_ms {
        values.insert("expires_at".into(), json!(expires));
    }
    Ok((values, expires_at_unix_ms))
}

fn extract_dpop_key(credentials: &BTreeMap<String, Value>) -> Result<DpopJwk, PluginError> {
    let raw = credentials
        .get("dpop_key")
        .or_else(|| credentials.get("dpopKey"))
        .ok_or_else(|| {
            auth_err("Google AI Ultra DPoP key is missing; authorize this account again")
        })?;
    let jwk: DpopJwk = serde_json::from_value(raw.clone())
        .map_err(|_| auth_err("Google AI Ultra DPoP key is malformed"))?;
    jwk.validate().map_err(auth_err)?;
    Ok(jwk)
}

fn parse_callback_params(callback_url: &str) -> Result<BTreeMap<String, String>, PluginError> {
    let parsed = url::Url::parse(callback_url.trim())
        .map_err(|_| invalid_err("Google OAuth callback URL is malformed"))?;
    let mut params = BTreeMap::new();
    for (k, v) in parsed.query_pairs() {
        params.insert(k.into_owned(), v.into_owned());
    }
    Ok(params)
}

fn form_encode(params: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish()
}

fn header_ci(headers: &Fields, name: &str) -> Option<String> {
    let raw = headers.get(name)?;
    let text = std::str::from_utf8(raw).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn load_session(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<UltraAuthSession, PluginError> {
    let bytes = host
        .read_private_state()?
        .ok_or_else(|| auth_err("Google AI Ultra OAuth session is missing; start sign-in again"))?;
    let session: UltraAuthSession = serde_json::from_slice(&bytes)
        .map_err(|_| auth_err("Google AI Ultra OAuth session is invalid; start sign-in again"))?;
    if session.version != 1
        || session.provider_id != provider.provider_id
        || session.channel != provider.channel
    {
        return Err(auth_err(
            "Google AI Ultra OAuth session does not match this channel; start sign-in again",
        ));
    }
    Ok(session)
}

fn save_session(host: &GuestHost, session: &UltraAuthSession) -> Result<(), PluginError> {
    let bytes = serde_json::to_vec(session)
        .map_err(|_| invalid_err("failed to encode Google AI Ultra OAuth session"))?;
    host.write_private_state(&bytes)
}

fn random_b64url_32() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn random_b64url_24() -> String {
    let mut bytes = [0u8; 24];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..8]);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_import_entry_accepts_opencode_export_array_and_flat_objects() {
        let exported = json!([
            {
                "integrationID": "google-ai-plan",
                "value": {
                    "type": "oauth",
                    "refresh": "r-1",
                    "metadata": { "email": "dev@example.com", "dpopKey": { "kty": "EC" } }
                }
            }
        ]);
        let entry = extract_import_entry(&exported);
        assert_eq!(entry["refresh"], "r-1");
        assert_eq!(entry["metadata"]["email"], "dev@example.com");

        let flat = json!({ "refresh": "r-2", "dpopKey": { "kty": "EC" } });
        assert_eq!(extract_import_entry(&flat)["refresh"], "r-2");
    }

    #[test]
    fn validate_id_token_checks_opencode_client_audience_and_nonce() {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "iss": "https://accounts.google.com",
                "aud": CLIENT_ID,
                "nonce": "n-123",
                "exp": now_unix_secs() + 3600,
                "sub": "sub-1",
                "email": "dev@example.com"
            })
            .to_string(),
        );
        let jwt = format!("{header}.{payload}.sig");
        let claims = validate_id_token(&jwt, "n-123").expect("valid id_token");
        assert_eq!(claims["sub"], "sub-1");
        assert!(validate_id_token(&jwt, "wrong-nonce").is_err());
    }
}
