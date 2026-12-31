use crate::{DataPrincipal, identifier::is_accepted_artifact_id};
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

pub const MAX_ARTIFACT_BYTES: u64 = 100 * 1024 * 1024;
pub type ArtifactByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ArtifactError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactId(String);

impl ArtifactId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 解析精确的 Artifact Reference；任何查询串、fragment 或后缀都视为无效。
    pub fn from_reference(reference: &str) -> Result<Self, ArtifactError> {
        let id = reference
            .strip_prefix("stravia://artifacts/")
            .filter(|id| is_accepted_artifact_id(id))
            .ok_or_else(|| ArtifactError::Invalid("invalid Artifact Reference".into()))?;
        Ok(Self::new(id))
    }

    pub fn reference(&self) -> String {
        format!("stravia://artifacts/{}", self.as_str())
    }
}

pub mod serde_path {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::ArtifactId;

    pub fn serialize<S>(id: &ArtifactId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&id.reference())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ArtifactId, D::Error>
    where
        D: Deserializer<'de>,
    {
        let path = String::deserialize(deserializer)?;
        if path.contains('?') || path.contains('#') {
            return Err(serde::de::Error::custom(
                "Artifact path must not contain options",
            ));
        }
        ArtifactId::from_reference(&path).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: ArtifactId,
    pub mime_type: String,
    pub size: u64,
}

impl ArtifactRef {
    pub fn reference(&self) -> String {
        self.id.reference()
    }
}

pub const DEFAULT_IMAGE_COMPRESSION_MIN_SOURCE_BYTES: u64 = 256 * 1024;
pub const DEFAULT_IMAGE_COMPRESSION_MAX_EDGE: u32 = 1568;
pub const DEFAULT_IMAGE_COMPRESSION_JPEG_QUALITY: u8 = 80;
pub const DEFAULT_IMAGE_COMPRESSION_TRIGGER_TOTAL_BYTES: u64 = 24 * 1024 * 1024;
pub const DEFAULT_IMAGE_COMPRESSION_TARGET_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_IMAGE_COMPRESSION_KEEP_RECENT_TURNS: u32 = 2;

pub const MIN_IMAGE_COMPRESSION_EDGE: u32 = 512;
pub const MAX_IMAGE_COMPRESSION_EDGE: u32 = 4096;
pub const MIN_IMAGE_COMPRESSION_JPEG_QUALITY: u8 = 50;
pub const MAX_IMAGE_COMPRESSION_JPEG_QUALITY: u8 = 95;
pub const MIN_IMAGE_COMPRESSION_BUDGET_BYTES: u64 = 1024 * 1024;
pub const MAX_IMAGE_COMPRESSION_BUDGET_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_IMAGE_COMPRESSION_KEEP_RECENT_TURNS: u32 = 10;

/// 代理推理出站内联图片的确定性降采样策略。
/// 默认开启：对 `tool_result` 中的超阈值图片做静态确定性降采样（零 Prompt Cache 失效），
/// 并在整次请求内联图片超过高水位时保留最近轮次原图、批量压历史至低水位以下。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageCompressionSettings {
    pub enabled: bool,
    pub tool_results_static: bool,
    pub budget_watermark: bool,
    pub min_source_bytes: u64,
    pub max_edge: u32,
    pub jpeg_quality: u8,
    pub trigger_total_bytes: u64,
    pub target_total_bytes: u64,
    pub keep_recent_turns: u32,
}

impl Default for ImageCompressionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            tool_results_static: true,
            budget_watermark: true,
            min_source_bytes: DEFAULT_IMAGE_COMPRESSION_MIN_SOURCE_BYTES,
            max_edge: DEFAULT_IMAGE_COMPRESSION_MAX_EDGE,
            jpeg_quality: DEFAULT_IMAGE_COMPRESSION_JPEG_QUALITY,
            trigger_total_bytes: DEFAULT_IMAGE_COMPRESSION_TRIGGER_TOTAL_BYTES,
            target_total_bytes: DEFAULT_IMAGE_COMPRESSION_TARGET_TOTAL_BYTES,
            keep_recent_turns: DEFAULT_IMAGE_COMPRESSION_KEEP_RECENT_TURNS,
        }
    }
}

impl ImageCompressionSettings {
    /// 稳定的衍生物缓存策略指纹；相同源图在同一指纹下跨轮产生逐字节一致的结果。
    pub fn profile_key(&self) -> String {
        format!(
            "proxy-img:v1:jpeg:e{}:q{}",
            self.max_edge, self.jpeg_quality
        )
    }

    pub fn validate(&self) -> Result<(), ArtifactError> {
        if !(MIN_IMAGE_COMPRESSION_EDGE..=MAX_IMAGE_COMPRESSION_EDGE).contains(&self.max_edge) {
            return Err(ArtifactError::Invalid(format!(
                "image compression max edge must be between {MIN_IMAGE_COMPRESSION_EDGE} and {MAX_IMAGE_COMPRESSION_EDGE}"
            )));
        }
        if !(MIN_IMAGE_COMPRESSION_JPEG_QUALITY..=MAX_IMAGE_COMPRESSION_JPEG_QUALITY)
            .contains(&self.jpeg_quality)
        {
            return Err(ArtifactError::Invalid(format!(
                "image compression JPEG quality must be between {MIN_IMAGE_COMPRESSION_JPEG_QUALITY} and {MAX_IMAGE_COMPRESSION_JPEG_QUALITY}"
            )));
        }
        if self.min_source_bytes > MAX_ARTIFACT_BYTES {
            return Err(ArtifactError::Invalid(
                "image compression minimum source size exceeds 100 MiB".into(),
            ));
        }
        if !(MIN_IMAGE_COMPRESSION_BUDGET_BYTES..=MAX_IMAGE_COMPRESSION_BUDGET_BYTES)
            .contains(&self.trigger_total_bytes)
        {
            return Err(ArtifactError::Invalid(
                "image compression trigger budget must be between 1 MiB and 128 MiB".into(),
            ));
        }
        if self.target_total_bytes < MIN_IMAGE_COMPRESSION_BUDGET_BYTES
            || self.target_total_bytes > self.trigger_total_bytes
        {
            return Err(ArtifactError::Invalid(
                "image compression target budget must be at least 1 MiB and at most the trigger budget".into(),
            ));
        }
        if self.keep_recent_turns > MAX_IMAGE_COMPRESSION_KEEP_RECENT_TURNS {
            return Err(ArtifactError::Invalid(format!(
                "image compression recent turns must be at most {MAX_IMAGE_COMPRESSION_KEEP_RECENT_TURNS}"
            )));
        }
        Ok(())
    }
}

/// 文件存储及传输配置。临时上传由所属 Key 的透明注入与客户端地址共同控制。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactSettings {
    /// 为空时不提供临时上传和客户端中转链接；不影响 API Key 直传。
    pub client_base_url: String,
    pub external_signed_downloads: bool,
    pub worker_s3_presigned_downloads: bool,
    pub file_public_base_url: Option<String>,
    pub s3: Option<ArtifactS3Settings>,
    pub image_compression: ImageCompressionSettings,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ArtifactS3Settings {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub credentials_expires_at: Option<i64>,
}

impl ArtifactS3Settings {
    /// Path-style 请求将桶名直接作为单一路径段，禁止 URL 控制字符及点段。
    pub fn validate_bucket(&self) -> Result<(), ArtifactError> {
        if matches!(self.bucket.as_str(), "" | "." | "..")
            || !self
                .bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err(ArtifactError::Invalid("invalid S3 bucket".into()));
        }
        Ok(())
    }
}

impl std::fmt::Debug for ArtifactS3Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactS3Settings")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

impl ArtifactSettings {
    /// Parse and validate persisted `artifact_settings` JSON; returns defaults when absent.
    pub fn parse_json(raw: Option<&str>) -> Result<Self, ArtifactError> {
        let settings = match raw {
            Some(value) => serde_json::from_str::<Self>(value).map_err(|error| {
                ArtifactError::Invalid(format!("Invalid artifact settings: {error}"))
            })?,
            None => Self::default(),
        };
        settings.validate()?;
        Ok(settings)
    }

    /// 首次设置和需要签发下载链接的请求必须具备有效地址；后续清空地址时使用 `validate`。
    pub fn validate_for_save(&self) -> Result<(), ArtifactError> {
        if self.client_base_url.is_empty() {
            return Err(ArtifactError::Invalid("client base URL is required".into()));
        }
        self.validate()
    }

    pub fn validate(&self) -> Result<(), ArtifactError> {
        fn base(value: &str) -> Result<(), ArtifactError> {
            let url = url::Url::parse(value)
                .map_err(|_| ArtifactError::Invalid("invalid file access base URL".into()))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(ArtifactError::Invalid("file access base must be an HTTP(S) URL without credentials, query or fragment".into()));
            }
            Ok(())
        }
        if !self.client_base_url.is_empty() {
            base(&self.client_base_url)?;
        }
        if let Some(public) = &self.file_public_base_url
            && !public.is_empty()
        {
            base(public)?;
        }
        if self.external_signed_downloads {
            base(
                self.file_public_base_url
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ArtifactError::Invalid("file public base URL is required".into())
                    })?,
            )?;
        }
        if let Some(s3) = &self.s3 {
            if s3.endpoint.trim() != s3.endpoint {
                return Err(ArtifactError::Invalid("invalid S3 endpoint".into()));
            }
            base(&s3.endpoint)?;
            s3.validate_bucket()?;
            if [&s3.region, &s3.access_key_id, &s3.secret_access_key]
                .iter()
                .any(|value| value.trim().is_empty())
            {
                return Err(ArtifactError::Invalid(
                    "S3 region, bucket and credentials are required".into(),
                ));
            }
        }
        self.image_compression.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactDownload {
    pub artifact: ArtifactRef,
    pub url: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub enum ArtifactSource {
    LocalPath(PathBuf),
    HttpsUrl(String),
}

#[derive(Debug, Clone)]
pub struct ArtifactReader {
    /// 打开时读取的资产过期时间（Unix 毫秒），不随后续续期更新。
    pub expires_at: i64,
    pub artifact: ArtifactRef,
    pub source: ArtifactSource,
    /// Retain for the full read, including lazy streaming of `source`.
    pub guard: std::sync::Arc<dyn ArtifactReadGuard>,
}

pub trait ArtifactReadGuard: std::fmt::Debug + Send + Sync {}
impl<T: std::fmt::Debug + Send + Sync> ArtifactReadGuard for T {}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ArtifactError {
    #[error("invalid Artifact: {0}")]
    Invalid(String),
    #[error("Artifact is not available")]
    NotFound,
    #[error("Artifact access is denied")]
    Forbidden,
    #[error("Artifact upload authentication failed")]
    Unauthorized,
    #[error("Artifact storage failed: {0}")]
    Storage(String),
}

#[async_trait]
pub trait ArtifactStore: Send + Sync {
    async fn configure(&self, settings: &ArtifactSettings) -> Result<(), ArtifactError>;
    /// 完整校验后按 DataPrincipal、MIME 与字节确定身份；重复内容复用并延长保留期。
    async fn ingest(
        &self,
        principal: &DataPrincipal,
        mime_type: &str,
        size: Option<u64>,
        bytes: ArtifactByteStream,
        retention: Duration,
    ) -> Result<ArtifactRef, ArtifactError>;
    async fn download(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
        settings: &ArtifactSettings,
    ) -> Result<ArtifactDownload, ArtifactError>;
    /// 新生成产物固定经客户端入口中继，不改变普通下载的直传策略。
    async fn download_relay(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
        settings: &ArtifactSettings,
    ) -> Result<ArtifactDownload, ArtifactError>;
    async fn read_download(&self, token: &str) -> Result<ArtifactReader, ArtifactError>;
    async fn read_bytes(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
    ) -> Result<(ArtifactRef, Bytes), ArtifactError>;

    async fn open(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
    ) -> Result<ArtifactReader, ArtifactError>;
    /// Reads verified artifact metadata without downloading remote object bytes.
    async fn inspect_metadata(
        &self,
        _principal: &DataPrincipal,
        _id: &ArtifactId,
    ) -> Result<Option<ArtifactRef>, ArtifactError> {
        Ok(None)
    }
    /// Issues a short-lived S3 SigV4 presigned GET URL for a Worker transfer when
    /// admin settings enable `worker_s3_presigned_downloads` and the object lives in S3.
    /// Returns `Ok(None)` to fall back to Platform-hosted `/worker/v1/transfers/{token}`.
    async fn presign_worker_download(
        &self,
        _principal: &DataPrincipal,
        _id: &ArtifactId,
        _lifetime: Duration,
        _settings: &ArtifactSettings,
    ) -> Result<Option<ArtifactDownload>, ArtifactError> {
        Ok(None)
    }
    async fn extend_retention(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
    ) -> Result<(), ArtifactError>;

    async fn sweep_expired(&self) -> Result<u64, ArtifactError>;
}

pub fn bytes_stream(bytes: Bytes) -> ArtifactByteStream {
    Box::pin(futures::stream::once(async move { Ok(bytes) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_reference_uses_exact_stravia_uri() {
        let id = "a".repeat(crate::identifier::LEGACY_DIGEST_ID_LEN);
        let path = format!("stravia://artifacts/{id}");
        assert_eq!(ArtifactId::from_reference(&path).unwrap().as_str(), id);
        assert_eq!(ArtifactId::new(&id).reference(), path);

        for invalid in [
            format!("sa:{id}"),
            format!("https://stravia/artifact/{id}"),
            format!("{path}?question=read%20this"),
            format!("{path}:download"),
            format!("stravia://artifacts/{id}/extra"),
            format!("stravia://artifacts/{id}#fragment"),
            format!(
                "stravia://artifacts/{}",
                "A".repeat(crate::identifier::LEGACY_DIGEST_ID_LEN)
            ),
        ] {
            assert!(
                ArtifactId::from_reference(&invalid).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn image_compression_defaults_enabled_and_backfills_legacy_json() {
        let defaults = ArtifactSettings::default();
        assert!(defaults.image_compression.enabled);
        assert!(defaults.image_compression.tool_results_static);
        assert!(defaults.image_compression.budget_watermark);
        assert_eq!(defaults.image_compression.max_edge, 1568);
        assert_eq!(defaults.image_compression.jpeg_quality, 80);
        assert_eq!(
            defaults.image_compression.profile_key(),
            "proxy-img:v1:jpeg:e1568:q80"
        );
        assert!(defaults.validate().is_ok());

        let legacy: ArtifactSettings = serde_json::from_str(
            r#"{"client_base_url":"https://client.example","external_signed_downloads":false}"#,
        )
        .unwrap();
        assert!(legacy.image_compression.enabled);
        assert!(legacy.image_compression.tool_results_static);
        assert!(legacy.image_compression.budget_watermark);
    }

    #[test]
    fn image_compression_validation_rejects_out_of_range_values() {
        let mut settings = ArtifactSettings::default();
        settings.image_compression.max_edge = 128;
        assert!(settings.validate().is_err());

        settings = ArtifactSettings::default();
        settings.image_compression.jpeg_quality = 99;
        assert!(settings.validate().is_err());

        settings = ArtifactSettings::default();
        settings.image_compression.target_total_bytes =
            settings.image_compression.trigger_total_bytes + 1;
        assert!(settings.validate().is_err());

        settings = ArtifactSettings::default();
        settings.image_compression.keep_recent_turns = 11;
        assert!(settings.validate().is_err());
    }
}
