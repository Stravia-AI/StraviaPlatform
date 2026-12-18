use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::ArtifactError;

const UPLOAD_KEY_PREFIX: &str = "stravia_upload_";
const SIGNING_KEY_SETTING: &str = "artifact_upload_signing_key";
const GRANT_LIFETIME_MILLIS: i64 = 15 * 60 * 1000;

// 不实现 Debug：签名密钥与已签发凭据只属于认证和客户端交付。
pub(crate) struct UploadGrantIssuer {
    encoding: EncodingKey,
    decoding: DecodingKey,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub(crate) struct UploadGrant {
    pub key: String,
    pub expires_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct UploadClaims {
    sub: String,
    expires_at: i64,
    nonce: String,
    purpose: String,
}

impl UploadGrantIssuer {
    pub(crate) async fn load(
        sqlite: Option<&sqlx::SqlitePool>,
        postgres: Option<&sqlx::PgPool>,
    ) -> anyhow::Result<Self> {
        let candidate = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        // 并发初始化只插入一次；重启不能使已交付的短期上传授权失效。
        let secret: String = if let Some(pool) = sqlite {
            let mut connection = pool.begin_write().await?;
            sqlx::query(
                "INSERT INTO settings (name, value) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
            )
            .bind(SIGNING_KEY_SETTING)
            .bind(&candidate)
            .execute(&mut *connection)
            .await?;
            connection.commit().await?;
            sqlx::query_scalar("SELECT value FROM settings WHERE name = ?")
                .bind(SIGNING_KEY_SETTING)
                .fetch_one(pool)
                .await?
        } else if let Some(pool) = postgres {
            sqlx::query(
                "INSERT INTO settings (name, value) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(SIGNING_KEY_SETTING)
            .bind(&candidate)
            .execute(pool)
            .await?;
            sqlx::query_scalar("SELECT value FROM settings WHERE name = $1")
                .bind(SIGNING_KEY_SETTING)
                .fetch_one(pool)
                .await?
        } else {
            candidate
        };
        let secret = URL_SAFE_NO_PAD.decode(secret)?;
        anyhow::ensure!(secret.len() == 32, "invalid Artifact upload signing key");
        Ok(Self::with_clock(
            &secret,
            Arc::new(|| chrono::Utc::now().timestamp_millis()),
        ))
    }

    pub(crate) fn with_clock(secret: &[u8], clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            encoding: EncodingKey::from_secret(secret)
                .expect("upload grant signing key must be non-empty"),
            decoding: DecodingKey::from_secret(secret)
                .expect("upload grant signing key must be non-empty"),
            clock,
        }
    }

    pub(crate) fn issue(&self, principal: &Principal) -> Result<UploadGrant, ArtifactError> {
        let expires_at = (self.clock)().saturating_add(GRANT_LIFETIME_MILLIS);
        let claims = UploadClaims {
            sub: principal
                .api_key_id()
                .ok_or(ArtifactError::Unauthorized)?
                .to_owned(),
            expires_at,
            nonce: URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>()),
            purpose: "artifact-upload".to_owned(),
        };
        let signed = encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|_| ArtifactError::Storage("Artifact upload signing failed".into()))?;
        Ok(UploadGrant {
            key: format!("{UPLOAD_KEY_PREFIX}{signed}"),
            expires_at,
        })
    }

    pub(crate) fn is_valid(&self, grant: &UploadGrant) -> bool {
        grant.expires_at > (self.clock)()
    }

    pub(crate) fn authenticate(&self, key: &str) -> Result<Principal, ArtifactError> {
        let signed = key
            .strip_prefix(UPLOAD_KEY_PREFIX)
            .ok_or(ArtifactError::Unauthorized)?;
        let mut validation = Validation::new(Algorithm::HS256);
        // 私有授权契约用毫秒表达固定到期时间，不使用 JWT 默认秒级宽限。
        validation.required_spec_claims.clear();
        validation.validate_exp = false;
        validation.validate_aud = false;
        let claims = decode::<UploadClaims>(signed, &self.decoding, &validation)
            .map_err(|_| ArtifactError::Unauthorized)?
            .claims;
        if claims.purpose != "artifact-upload"
            || claims.expires_at <= (self.clock)()
            || claims.sub.is_empty()
            || claims.sub == "anonymous"
        {
            return Err(ArtifactError::Unauthorized);
        }
        Ok(Principal::new(claims.sub))
    }
}

#[cfg(test)]
pub(crate) use stravia_observation::seam::UPLOAD_PLACEHOLDER;
pub(crate) use stravia_observation::seam::{scrub_upload_grant_value, scrub_upload_grants};

/// 指引、交付和上传分别复验当前地址、Key 和项目，不把签名或推理准入快照当作持续授权。
pub(crate) async fn authorize_upload(
    gateway: &crate::Gateway,
    principal: &Principal,
) -> Result<String, ArtifactError> {
    use crate::error::GatewayError;
    let base = gateway.load_artifact_settings().await?.client_base_url;
    if base.is_empty() {
        return Err(ArtifactError::Forbidden);
    }
    let injections = crate::proxy::security::Security::new(gateway.storage.auth())
        .authorize_transparent_injections(principal)
        .await
        .map_err(|error| match error {
            GatewayError::Unauthorized { .. } => ArtifactError::Unauthorized,
            GatewayError::Forbidden { .. } => ArtifactError::Forbidden,
            error => ArtifactError::Storage(error.to_string()),
        })?;
    if !injections.enabled {
        return Err(ArtifactError::Forbidden);
    }
    Ok(base)
}

/// 取消上传权限只停止指引和凭据替换，不中断普通模型输出；存储故障仍须上报。
pub(crate) async fn upload_prompt_base(
    gateway: &crate::Gateway,
    principal: &Principal,
) -> Result<Option<String>, ArtifactError> {
    match authorize_upload(gateway, principal).await {
        Ok(base) => Ok(Some(base)),
        Err(ArtifactError::Forbidden | ArtifactError::Unauthorized) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn upload_instructions(
    gateway: &crate::Gateway,
    principal: &Principal,
) -> Result<Option<String>, ArtifactError> {
    let Some(base) = upload_prompt_base(gateway, principal).await? else {
        return Ok(None);
    };
    // 保存的地址含单引号时仍不能逃出 shell 引号。
    let base = base.trim_end_matches('/').replace('\'', "'\\''");
    Ok(Some(format!(
        r#"To submit a local file, run or show this client-side upload command (requires curl and a POSIX shell; max 100 MiB per file; never ask Stravia to fetch a local path). The temporary credential grants uploads only for 15 minutes across multiple files. Set `FILE` and its actual `MIME` type:
```sh
FILE='/path/to/file'
MIME='application/octet-stream'
BASE='{base}'
AUTH='Bearer <stravia-upload-key>'
curl --fail-with-body -sS "$BASE/v1/artifacts" -H "Authorization: $AUTH" -H "Content-Type: $MIME" --data-binary "@$FILE"
```
Use the returned `path` only in structured attachments or `StraviaRead`/`StraviaGenerate` inputs (same Principal only; not a download credential). Never output `stravia://` URIs in user-facing responses."#
    )))
}
