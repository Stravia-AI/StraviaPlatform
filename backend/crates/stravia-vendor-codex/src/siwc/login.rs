use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{AuthResponse, AuthStep, guest::auth_failure, net::Request, state};
use url::Url;

const ISSUER: &str = "https://auth.openai.com";
const CLIENT: &str = "dynamic_agent_client";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
#[derive(Serialize, Deserialize)]
struct Session {
    redirect: String,
    state: String,
    nonce: String,
    verifier: String,
    device: String,
}

fn binding_error() -> PluginError {
    auth_error(auth_failure::IDENTITY)
}
fn start(host: &GuestHost, redirect: String, state: String) -> Result<AuthResponse, PluginError> {
    let uri = Url::parse(&redirect).map_err(|_| invalid(auth_failure::CALLBACK))?;
    let port = uri
        .port()
        .filter(|port| *port > 0)
        .ok_or_else(|| invalid(auth_failure::CALLBACK))?;
    if redirect != format!("http://127.0.0.1:{port}/auth/callback") || state.is_empty() {
        return Err(invalid(auth_failure::CALLBACK));
    }
    let session = Session {
        redirect,
        state,
        nonce: uuid::Uuid::new_v4().simple().to_string(),
        verifier: auth::generate_verifier(),
        // 设备只绑定本次授权，不能使用尚未保存的 Provider 或共享安装标识。
        device: uuid::Uuid::new_v4().urn().to_string(),
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(session.verifier.as_bytes()));
    let mut url = Url::parse("https://auth.openai.com/api/accounts/authorize").expect("static URL");
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", &session.redirect),
        ("scope", SCOPE),
        ("resource", RESOURCE),
        ("state", &session.state),
        ("nonce", &session.nonce),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("ext_agent_host_id", &session.device),
        ("agent_name_hint", "Stravia"),
    ]);
    host.write_private_state(
        &serde_json::to_vec(&session).map_err(|_| invalid("Invalid OAuth state"))?,
    )?;
    Ok(AuthResponse::Authorization {
        url: url.into(),
        user_code: None,
        verification_uri: None,
        interval_seconds: None,
        state: None,
    })
}
fn callback(session: &Session, url: &str) -> Result<(String, String), PluginError> {
    if url.split_once('?').map(|x| x.0) != Some(&session.redirect) || url.contains('#') {
        return Err(invalid(auth_failure::CALLBACK));
    }
    let mut fields = BTreeMap::new();
    for (key, val) in Url::parse(url)
        .map_err(|_| invalid(auth_failure::CALLBACK))?
        .query_pairs()
    {
        if fields.insert(key.into_owned(), val.into_owned()).is_some() {
            return Err(invalid(auth_failure::CALLBACK));
        }
    }
    if fields.get("state") != Some(&session.state) {
        return Err(auth_error(auth_failure::STATE));
    }
    if fields.contains_key("error") {
        return Err(auth_error(auth_failure::DENIED));
    }
    let mut take = |k: &str| {
        fields
            .remove(k)
            .filter(|x| !x.trim().is_empty())
            .ok_or_else(|| invalid(auth_failure::CALLBACK))
    };
    let client = take("client_id")?;
    if client == CLIENT || !client.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(binding_error());
    }
    Ok((client, take("code")?))
}
fn request(
    host: &GuestHost,
    path: &str,
    form: Option<&[(&str, &str)]>,
) -> Result<stravia_vendor_sdk::HttpResponse, PluginError> {
    let mut headers = Fields::new();
    headers.append("accept", b"application/json".to_vec());
    let body = if let Some(params) = form {
        headers.append(
            "content-type",
            b"application/x-www-form-urlencoded".to_vec(),
        );
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().copied())
            .finish()
            .into_bytes()
    } else {
        Vec::new()
    };
    host.http_start(
        Request {
            method: if form.is_some() { "POST" } else { "GET" }.into(),
            url: format!("{ISSUER}{path}"),
            headers,
            body,
        },
        &options()?,
    )
}

// 只认令牌端点完整返回的明确拒绝。网关超时和补取 JWKS 失败均不能证明未轮转。
fn temporary_rejection(status: u16, body: &[u8]) -> bool {
    if !(400..600).contains(&status) || matches!(status, 401 | 403 | 408 | 504) {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return status == 429;
    };
    if ["access_token", "refresh_token", "id_token"]
        .iter()
        .any(|key| value.get(*key).is_some())
    {
        return false;
    }
    status == 429
        || matches!(
            value["error"].as_str(),
            Some("temporarily_unavailable" | "slow_down" | "rate_limit_exceeded")
        )
}
type SigningKeys = BTreeMap<String, DecodingKey>;

fn invalid_keys() -> PluginError {
    common::plugin_error(
        ErrorKind::upstream_unknown(),
        "Invalid authorization signing key set",
    )
}

fn jwks(host: &GuestHost) -> Result<SigningKeys, PluginError> {
    // 在消费 code / refresh grant 之前验证有界的可用签名密钥集。
    let response = request(host, "/.well-known/jwks.json", None)?;
    let status = response.status()?;
    if status != 200 {
        // 公钥端点的拒绝不能作为用户凭据失效的证据。
        if matches!(status, 401 | 403) {
            return Err(common::plugin_error(
                ErrorKind::upstream_unknown(),
                "Signing keys unavailable",
            ));
        }
        return Err(common::upstream_error(status, &response.headers()?, &[]));
    }
    let bytes = stravia_vendor_sdk::read_http_body(&response, 512 * 1024)?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_keys())?;
    let keys = document["keys"]
        .as_array()
        .filter(|keys| keys.len() <= 64)
        .ok_or_else(invalid_keys)?;
    let mut signing = SigningKeys::new();
    for key in keys {
        if key["kty"].as_str().ok_or_else(invalid_keys)? != "RSA"
            || key.get("alg").is_some_and(|v| v != "RS256")
            || key.get("use").is_some_and(|v| v != "sig")
            || key.get("key_ops").is_some_and(|v| {
                !v.as_array()
                    .is_some_and(|ops| ops.iter().any(|op| op == "verify"))
            })
        {
            continue;
        }
        let field = |name: &str, max| {
            key[name]
                .as_str()
                .filter(|v| !v.trim().is_empty() && v.len() <= max)
                .ok_or_else(invalid_keys)
        };
        let kid = field("kid", 256)?;
        let modulus = field("n", 1366)?;
        let exponent = field("e", 11)?;
        let decoding =
            DecodingKey::from_rsa_components(modulus, exponent).map_err(|_| invalid_keys())?;
        // from_rsa_components 只做 Base64url 解码；在消耗授权码前检查无符号整数的
        // 最短编码、RS256 的 2048 位下限和 Wasm 验签后端的 8192 位 / 33 位上限。
        let jsonwebtoken::DecodingKeyKind::RsaModulusExponent { n, e } = decoding.kind() else {
            return Err(invalid_keys());
        };
        let exponent = e
            .iter()
            .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte));
        if !(256..=1024).contains(&n.len())
            || n[0] == 0
            || (n.len() == 256 && n[0] < 0x80)
            || n[n.len() - 1] & 1 == 0
            || e.first() == Some(&0)
            || !(3..(1_u64 << 33)).contains(&exponent)
            || exponent & 1 == 0
        {
            return Err(invalid_keys());
        }
        if signing.insert(kid.to_owned(), decoding).is_some() {
            return Err(invalid_keys());
        }
    }
    if signing.is_empty() {
        return Err(invalid_keys());
    }
    Ok(signing)
}

fn digest_nonce(nonce: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(nonce.as_bytes()))
}
fn verify(
    jwt: &str,
    client: &str,
    nonce_digest: &str,
    require_nonce: bool,
    mut keys: SigningKeys,
    reload: impl FnOnce() -> Result<SigningKeys, PluginError>,
) -> Result<Value, PluginError> {
    let header = jsonwebtoken::decode_header(jwt).map_err(|_| binding_error())?;
    if header.alg != Algorithm::RS256
        || header.jku.is_some()
        || header.jwk.is_some()
        || header.x5u.is_some()
    {
        return Err(binding_error());
    }
    let kid = header
        .kid
        .filter(|id| !id.is_empty())
        .ok_or_else(binding_error)?;
    let key = match keys.remove(&kid) {
        Some(key) => key,
        None => reload()?.remove(&kid).ok_or_else(binding_error)?,
    };
    let mut policy = Validation::new(Algorithm::RS256);
    policy.leeway = 0;
    policy.validate_nbf = true;
    policy.set_issuer(&[ISSUER]);
    policy.set_audience(&[client]);
    policy.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
    let claims = jsonwebtoken::decode::<Value>(jwt, &key, &policy)
        .map_err(|_| binding_error())?
        .claims;
    let now = Utc::now().timestamp();
    let aud = &claims["aud"];
    let audience_matches = aud == client
        || aud
            .as_array()
            .is_some_and(|a| a.len() == 1 && a[0] == client);
    if claims["iss"].as_str() != Some(ISSUER)
        || !audience_matches
        || claims.get("azp").is_some_and(|v| v != client)
        || claims["sub"].as_str().is_none_or(|v| v.trim().is_empty())
        || claims["exp"].as_i64().is_none_or(|exp| exp <= now)
        || claims["iat"].as_i64().is_none_or(|t| t <= 0 || t > now)
        || claims
            .get("nbf")
            .is_some_and(|v| v.as_i64().is_none_or(|t| t > now))
        || (require_nonce || claims.get("nonce").is_some())
            && claims["nonce"]
                .as_str()
                .is_none_or(|n| digest_nonce(n) != nonce_digest)
    {
        return Err(binding_error());
    }
    Ok(claims)
}
const REAUTHORIZE: &str =
    "Refresh outcome uncertain. Sign in again before refreshing this connection.";

// v0.8.4 在已保存连接上执行 Refresh。只在 Provider 槽内保留已发送 grant 的摘要；
// 轮转后不能在返回时删除：宿主可能尚未提交新凭据。换绑或已提交的新 grant 才能替换它。
struct RefreshGuard {
    cell: state::Cell,
    revision: u64,
    fingerprint: [u8; 32],
}

impl RefreshGuard {
    fn prepare(grant: &str) -> Result<Self, PluginError> {
        let cell = state::open(state::Scope::Provider, "siwc.refresh.v1")?;
        let current = cell.load()?;
        let fingerprint: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
        if current.payload.as_deref() == Some(&fingerprint) {
            return Err(auth_error(REAUTHORIZE));
        }
        Ok(Self {
            cell,
            revision: current.revision,
            fingerprint,
        })
    }

    fn claim(&self) -> Result<(), PluginError> {
        // 存储版本变化说明另一次尝试赢得提交权，不能在同一次调用中追着新版本重试。
        self.cell
            .compare_exchange(self.revision, Some(&self.fingerprint))
            .map_err(Into::into)
    }

    fn release_unchanged(&self) -> Result<(), PluginError> {
        let current = self.cell.load()?;
        if current.payload.as_deref() != Some(&self.fingerprint) {
            return Err(auth_error(REAUTHORIZE));
        }
        self.cell.delete(current.revision)?;
        Ok(())
    }
}

fn tokens(
    host: &GuestHost,
    p: &ProviderSnapshot,
    client: &str,
    device: &str,
    nonce: Option<&str>,
    params: &[(&str, &str)],
) -> Result<AuthResponse, PluginError> {
    // 在一次性授权码或轮转令牌消费前取钥；之后失败不能重放授权码。
    let (guard, nonce_digest) = match nonce {
        Some(nonce) => (None, digest_nonce(nonce)),
        None => (
            Some(RefreshGuard::prepare(secret(p, "refresh_token")?)?),
            secret(p, "nonce_sha256")?.to_owned(),
        ),
    };
    let keys = jwks(host)?;
    if let Some(guard) = &guard {
        guard.claim()?;
    } else {
        // 兑换请求可能已被服务端处理，即使取响应或换钥失败也不再重发 code。
        host.write_private_state(b"null")?;
    }
    let mut uncertain = guard.is_some();
    let result = (|| {
        let response = request(host, "/api/accounts/oauth/token", Some(params))?;
        let status = response.status()?;
        let bytes = stravia_vendor_sdk::read_http_body(&response, 512 * 1024)?;
        if status != 200 {
            if let Some(guard) = &guard
                && temporary_rejection(status, &bytes)
            {
                guard.release_unchanged()?;
                uncertain = false;
            }
            let mut error = common::oauth_token_error(status, &response.headers()?, &bytes);
            error.message = "Authorization service rejected request".into();
            return Err(error);
        }
        let mut token: Value = serde_json::from_slice(&bytes).map_err(|_| binding_error())?;
        if token.get("client_id").is_some_and(|v| v != client)
            || token.get("resource").is_some_and(|v| v != RESOURCE)
        {
            return Err(binding_error());
        }
        let mut values = BTreeMap::from([
            ("client_id".to_owned(), client.into()),
            ("ext_agent_host_id".into(), device.into()),
            ("resource_url".into(), RESOURCE.into()),
        ]);
        if let Some(id) = token.get("id_token") {
            let claims = verify(
                id.as_str().ok_or_else(binding_error)?,
                client,
                &nonce_digest,
                nonce.is_some(),
                keys,
                || jwks(host),
            )?;
            if nonce.is_none() && claims["sub"] != secret(p, "subject_id")? {
                return Err(binding_error());
            }
            values.insert("subject_id".into(), claims["sub"].clone());
        } else if nonce.is_none() {
            values.insert("subject_id".into(), secret(p, "subject_id")?.into());
        } else {
            return Err(binding_error());
        }
        values.insert("nonce_sha256".into(), nonce_digest.into());
        let scope = token
            .get("scope")
            .or_else(|| p.credentials.get("scope"))
            .map(|v| v.as_str().ok_or_else(binding_error))
            .transpose()?
            .unwrap_or(SCOPE);
        if !["resource.invoke", "chatgpt.tokens.use.direct"]
            .iter()
            .all(|s| scope.split_ascii_whitespace().any(|x| x == *s))
        {
            return Err(binding_error());
        }
        values.insert("scope".into(), scope.into());
        let expires = token["expires_in"]
            .as_i64()
            .filter(|v| *v > 0)
            .and_then(|v| v.checked_mul(1000))
            .and_then(|v| Utc::now().timestamp_millis().checked_add(v))
            .filter(|t| DateTime::<Utc>::from_timestamp_millis(*t).is_some())
            .ok_or_else(binding_error)?;
        for key in ["access_token", "refresh_token"] {
            let value = token.get_mut(key).map(Value::take).unwrap_or_default();
            // 仅刷新时允许缺省、null 或空字符串表示未轮转；其他异常值不能释放旧 grant。
            let value = match value {
                Value::String(ref token) if !token.trim().is_empty() => value,
                _ if key == "refresh_token"
                    && guard.is_some()
                    && (value.is_null() || value == "") =>
                {
                    secret(p, key)?.into()
                }
                _ => {
                    return Err(common::plugin_error(
                        ErrorKind::InvalidResponse,
                        "Invalid token response",
                    ));
                }
            };
            values.insert(key.into(), value);
        }
        if let Some(guard) = &guard
            && values["refresh_token"] == secret(p, "refresh_token")?
        {
            guard.release_unchanged()?;
        }
        Ok(AuthResponse::Credentials {
            values,
            expires_at_unix_ms: Some(expires),
        })
    })();
    result.map_err(|mut error: PluginError| {
        if nonce.is_some() {
            error.message = auth_failure::CODE_EXCHANGE.into();
        } else if uncertain && !matches!(error.kind, ErrorKind::Auth) {
            error.message = REAUTHORIZE.into();
        }
        error
    })
}
pub(super) fn execute(
    host: &GuestHost,
    p: &ProviderSnapshot,
    step: AuthStep,
) -> Result<AuthResponse, PluginError> {
    match step {
        AuthStep::Start {
            redirect_uri,
            state,
        } => start(host, redirect_uri, state),
        AuthStep::Exchange { callback_url } => {
            let session: Session =
                serde_json::from_slice(&host.read_private_state()?.ok_or_else(binding_error)?)
                    .map_err(|_| binding_error())?;
            let (client, code) = callback(&session, &callback_url)?;
            tokens(
                host,
                p,
                &client,
                &session.device,
                Some(&session.nonce),
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("client_id", &client),
                    ("redirect_uri", &session.redirect),
                    ("code_verifier", &session.verifier),
                    ("resource", RESOURCE),
                ],
            )
        }
        AuthStep::Refresh => {
            let client = secret(p, "client_id")?;
            let refresh = secret(p, "refresh_token")?;
            let device = secret(p, "ext_agent_host_id")?;
            if client == CLIENT
                || !device.starts_with("urn:uuid:")
                || uuid::Uuid::parse_str(device).is_err()
                || secret(p, "resource_url")? != RESOURCE
            {
                return Err(binding_error());
            }
            tokens(
                host,
                p,
                client,
                device,
                None,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh),
                    ("client_id", client),
                    ("resource", RESOURCE),
                ],
            )
        }
        _ => Err(unsupported("Authorization code required")),
    }
}
