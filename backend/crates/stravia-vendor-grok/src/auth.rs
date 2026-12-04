//! Cursor DeepControl OAuth authentication for Grok Build 2.0.9 unified.
//!
//! Captured wire flow:
//! - Start: generates PKCE verifier + S256 challenge + UUID, opens
//!   `https://cursor.com/loginDeepControl?challenge=...&uuid=...&mode=login&redirectTarget=cli&surface=grok-build`
//! - Poll: `POST https://api2.cursor.sh/auth/poll` with `{"uuid":...,"verifier":...}`
//! - Refresh: `POST https://api2.cursor.sh/oauth/token` with `{"grant_type":"refresh_token","refresh_token":...}`

use std::collections::BTreeMap;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    AuthRequest, AuthResponse, AuthStep, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
    read_http_body,
};

use crate::{
    CURSOR_LOGIN_BASE_URL, MAX_JSON_BODY, api_base_url, grok_shell_user_agent, net_fields,
    shell_net_options,
};

const POLL_INTERVAL_SECS: u32 = 3;
const FALLBACK_SESSION_TTL_SECS: i64 = 30 * 24 * 3600;

#[derive(Debug, Serialize, Deserialize)]
struct DeepControlState {
    uuid: String,
    verifier: String,
}

#[derive(Debug, Deserialize)]
struct PollResponse {
    #[serde(rename = "accessToken", alias = "access_token")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken", alias = "refresh_token")]
    refresh_token: Option<String>,
    #[serde(rename = "authId", alias = "auth_id")]
    auth_id: Option<String>,
    #[serde(rename = "expiresIn", alias = "expires_in")]
    expires_in: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RefreshResponse {
    #[serde(alias = "accessToken")]
    access_token: Option<String>,
    #[serde(alias = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(alias = "expiresIn")]
    expires_in: Option<i64>,
    #[serde(alias = "authId")]
    auth_id: Option<String>,
}

#[derive(Debug, Default)]
struct JwtClaims {
    sub: Option<String>,
    email: Option<String>,
    exp: Option<i64>,
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AuthRequest,
) -> Result<AuthResponse, PluginError> {
    match request.step {
        AuthStep::Start { .. } => start_deep_control(host),
        AuthStep::Poll => poll_deep_control(host, provider),
        AuthStep::Refresh => refresh_token(host, provider, None),
        AuthStep::RefreshToken { refresh_token: rt } => refresh_token(host, provider, Some(rt)),
        AuthStep::Revoke => Ok(AuthResponse::Revoked),
        AuthStep::Exchange { .. } | AuthStep::ManualInput { .. } => Err(common::plugin_error(
            ErrorKind::Unsupported,
            "Grok Build 2.0.9 uses Cursor DeepControl polling, not callback or manual exchange",
        )),
    }
}

fn start_deep_control(host: &GuestHost) -> Result<AuthResponse, PluginError> {
    let uuid = uuid::Uuid::new_v4().to_string();
    let verifier = generate_pkce_verifier();
    let challenge = pkce_s256_challenge(&verifier);
    let login_url = format!(
        "{CURSOR_LOGIN_BASE_URL}/loginDeepControl?challenge={}&uuid={}&mode=login&redirectTarget=cli&surface=grok-build",
        urlencoding::encode(&challenge),
        urlencoding::encode(&uuid),
    );
    let encoded = serde_json::to_vec(&DeepControlState {
        uuid: uuid.clone(),
        verifier,
    })
    .map_err(|e| common::plugin_error(ErrorKind::Invalid, format!("encode login state: {e}")))?;
    host.write_private_state(&encoded)?;

    Ok(AuthResponse::Authorization {
        url: login_url.clone(),
        user_code: Some(uuid),
        verification_uri: Some(login_url),
        interval_seconds: Some(POLL_INTERVAL_SECS),
        state: None,
    })
}

fn poll_deep_control(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<AuthResponse, PluginError> {
    let raw = host
        .read_private_state()?
        .ok_or_else(|| common::plugin_error(ErrorKind::Invalid, "missing Grok login poll state"))?;
    let state: DeepControlState = serde_json::from_slice(&raw).map_err(|e| {
        common::plugin_error(ErrorKind::Invalid, format!("invalid Grok login state: {e}"))
    })?;

    let url = format!("{}/auth/poll", api_base_url(provider));
    let body = serde_json::to_vec(&json!({
        "uuid": state.uuid,
        "verifier": state.verifier,
    }))
    .map_err(|e| common::plugin_error(ErrorKind::Invalid, format!("encode poll body: {e}")))?;

    let headers = vec![
        ("content-type".into(), "application/json".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        ("x-cursor-host-app-name".into(), "grok-build".into()),
        ("accept".into(), "*/*".into()),
        ("user-agent".into(), grok_shell_user_agent()),
        ("accept-encoding".into(), "gzip, br, zstd, deflate".into()),
    ];
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url,
            headers: net_fields(headers),
            body,
        },
        &shell_net_options(),
    )?;
    let status = response.status()?;
    let payload = read_http_body(&response, MAX_JSON_BODY)?;
    if status == 404 || status == 202 || (status == 200 && payload.is_empty()) {
        return Ok(AuthResponse::Pending {
            retry_after_seconds: Some(POLL_INTERVAL_SECS),
        });
    }
    if status == 400 || status == 410 {
        let text = String::from_utf8_lossy(&payload);
        if text.to_ascii_lowercase().contains("pending")
            || text.to_ascii_lowercase().contains("waiting")
        {
            return Ok(AuthResponse::Pending {
                retry_after_seconds: Some(POLL_INTERVAL_SECS),
            });
        }
        return Err(common::plugin_error(
            ErrorKind::Auth,
            format!("Cursor DeepControl poll rejected ({status}): {text}"),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(PluginError {
            kind: ErrorKind::upstream(None, None),
            message: format!(
                "Cursor DeepControl poll failed with status {status}: {}",
                String::from_utf8_lossy(&payload)
            ),
            upstream_status: Some(status),
        });
    }
    let parsed: PollResponse = serde_json::from_slice(&payload).map_err(|e| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            format!("invalid Cursor DeepControl poll JSON: {e}"),
        )
    })?;
    let Some(access_token) = parsed
        .access_token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    else {
        return Ok(AuthResponse::Pending {
            retry_after_seconds: Some(POLL_INTERVAL_SECS),
        });
    };
    let refresh_token = parsed
        .refresh_token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(build_credentials(
        access_token,
        refresh_token,
        parsed.expires_in,
        parsed.auth_id,
    ))
}

fn refresh_token(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request_refresh: Option<String>,
) -> Result<AuthResponse, PluginError> {
    let refresh = request_refresh
        .or_else(|| {
            provider
                .credentials
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            common::plugin_error(ErrorKind::Auth, "Cursor OAuth refresh token is missing")
        })?;

    let url = format!("{}/oauth/token", api_base_url(provider));
    let body = serde_json::to_vec(&json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh,
    }))
    .map_err(|e| common::plugin_error(ErrorKind::Invalid, format!("encode refresh body: {e}")))?;

    let headers = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "*/*".into()),
        ("user-agent".into(), grok_shell_user_agent()),
        ("accept-encoding".into(), "gzip, br, zstd, deflate".into()),
    ];
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url,
            headers: net_fields(headers),
            body,
        },
        &shell_net_options(),
    )?;
    let status = response.status()?;
    let payload = read_http_body(&response, MAX_JSON_BODY)?;
    if !(200..300).contains(&status) {
        let kind = if matches!(status, 400 | 401 | 403) {
            ErrorKind::Auth
        } else {
            ErrorKind::upstream(None, None)
        };
        return Err(PluginError {
            kind,
            message: format!(
                "Cursor token refresh failed with status {status}: {}",
                String::from_utf8_lossy(&payload)
            ),
            upstream_status: Some(status),
        });
    }
    let parsed: RefreshResponse = serde_json::from_slice(&payload).map_err(|e| {
        common::plugin_error(
            ErrorKind::InvalidResponse,
            format!("invalid Cursor refresh JSON: {e}"),
        )
    })?;
    let access_token = parsed
        .access_token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            common::plugin_error(
                ErrorKind::InvalidResponse,
                "Cursor refresh response missing access_token",
            )
        })?;
    let rotated_refresh = parsed
        .refresh_token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or(Some(refresh));
    Ok(build_credentials(
        access_token,
        rotated_refresh,
        parsed.expires_in,
        parsed.auth_id,
    ))
}

fn build_credentials(
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    auth_id: Option<String>,
) -> AuthResponse {
    let claims = decode_jwt_claims(&access_token);
    let now = chrono::Utc::now();
    let expires_at = claims
        .exp
        .and_then(|exp| chrono::DateTime::from_timestamp(exp, 0))
        .or_else(|| {
            expires_in
                .filter(|secs| *secs > 0)
                .map(|secs| now + chrono::Duration::seconds(secs))
        })
        .unwrap_or_else(|| now + chrono::Duration::seconds(FALLBACK_SESSION_TTL_SECS));

    let mut values = BTreeMap::new();
    values.insert("access_token".into(), Value::String(access_token));
    if let Some(rt) = refresh_token {
        values.insert("refresh_token".into(), Value::String(rt));
    }
    values.insert("scheme".into(), Value::String("Bearer".into()));
    values.insert("auth_mode".into(), Value::String("oidc".into()));
    values.insert(
        "oidc_issuer".into(),
        Value::String(CURSOR_LOGIN_BASE_URL.into()),
    );
    values.insert("coding_data_retention_opt_out".into(), Value::Bool(true));
    if let Some(sub) = claims.sub {
        values.insert("user_id".into(), Value::String(sub));
    }
    if let Some(email) = claims.email {
        values.insert("email".into(), Value::String(email));
    }
    if let Some(id) = auth_id.filter(|s| !s.trim().is_empty()) {
        values.insert("auth_id".into(), Value::String(id));
    }

    AuthResponse::Credentials {
        values,
        expires_at_unix_ms: Some(expires_at.timestamp_millis()),
    }
}

fn generate_pkce_verifier() -> String {
    let mut bytes = [0u8; 32];
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    bytes[0..16].copy_from_slice(first.as_bytes());
    bytes[16..32].copy_from_slice(second.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn decode_jwt_claims(token: &str) -> JwtClaims {
    let Some(payload_b64) = token.split('.').nth(1) else {
        return JwtClaims::default();
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
    else {
        return JwtClaims::default();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return JwtClaims::default();
    };
    JwtClaims {
        sub: value
            .get("sub")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        email: value
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        exp: value.get("exp").and_then(Value::as_i64),
    }
}
