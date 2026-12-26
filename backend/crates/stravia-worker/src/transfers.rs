use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use stravia_runtime_contract::artifact::{
    ArtifactByteStream, ArtifactError, ArtifactId, ArtifactSettings, ArtifactStore,
    MAX_ARTIFACT_BYTES,
};
use stravia_runtime_contract::{DataPrincipal, Principal};
use stravia_worker_contract::{
    MAX_TRANSFER_OBJECT_BYTES, RedactedSecret, TRANSFER_GRANT_TTL_MS, TransferAuthMode,
    TransferGrant, TransferMethod, TransferUploadResponse, UploadReceipt,
    WORKER_TRANSFERS_PATH_PREFIX,
};

use crate::crypto::new_uuid_v7;
use crate::ephemeral_store::{EphemeralStoreError, EphemeralTransferStore};
use crate::seams::OrphanEphemeralFileCleaner;
use crate::store::DynWorkerStorage;
use crate::types::{
    DownloadTransferSource, IssueTransferGrant, TransferDirection, TransferGrantStatus,
    TransferGrantSweepResult, WorkerTransferGrantRecord,
};

#[derive(Debug, Clone)]
pub struct IssueDownloadGrantRequest {
    pub worker_id: String,
    pub task_id: String,
    pub principal: Option<String>,
    pub source: DownloadTransferSource,
    pub ttl_ms: Option<i64>,
    pub expected_sha256: Option<String>,
}

#[derive(Clone)]
pub struct IssuedWorkerDownloadGrant {
    pub grant: TransferGrant,
    pub token_hash: Option<String>,
    pub raw_token: Option<RedactedSecret>,
}

impl fmt::Debug for IssuedWorkerDownloadGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedWorkerDownloadGrant")
            .field("grant", &self.grant)
            .field("token_hash", &self.token_hash)
            .field("raw_token", &self.raw_token)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct IssueUploadGrantRequest {
    pub worker_id: String,
    pub task_id: String,
    pub principal: String,
    pub max_bytes: Option<u64>,
    pub allowed_mime_prefixes: Vec<String>,
    pub ttl_ms: Option<i64>,
}

#[derive(Clone)]
pub struct IssuedWorkerUploadGrant {
    pub grant: TransferGrant,
    pub token_hash: String,
    pub raw_token: RedactedSecret,
}

impl fmt::Debug for IssuedWorkerUploadGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedWorkerUploadGrant")
            .field("grant", &self.grant)
            .field("token_hash", &self.token_hash)
            .field("raw_token", &self.raw_token)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct AuthorizedTransferDownload {
    pub record: WorkerTransferGrantRecord,
    pub source: DownloadTransferSource,
}

#[derive(Debug, Clone)]
pub struct AuthorizedTransferUpload {
    pub record: WorkerTransferGrantRecord,
    pub principal: DataPrincipal,
    pub effective_max_bytes: u64,
    pub allowed_mime_prefixes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TransferServiceError {
    #[error("invalid transfer grant request: {0}")]
    InvalidInput(String),
    #[error("transfer grant not found")]
    NotFound,
    #[error("transfer source object not found")]
    SourceNotFound,
    #[error("transfer grant belongs to a different worker")]
    WorkerMismatch,
    #[error("HTTP method does not match transfer grant direction")]
    MethodMismatch { allowed: &'static str },
    #[error("transfer grant has already been consumed")]
    AlreadyConsumed,
    #[error("transfer grant has been revoked")]
    Revoked,
    #[error("transfer grant has expired")]
    Expired,
    #[error("transfer payload exceeds max {max_bytes} bytes")]
    PayloadTooLarge { max_bytes: u64 },
    #[error("{0}")]
    UnsupportedMediaType(String),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error("artifact storage is unavailable: {0}")]
    StorageUnavailable(String),
    #[error("internal transfer failure: {0}")]
    Internal(String),
}

impl TransferServiceError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_transfer_request",
            Self::NotFound => "transfer_grant_not_found",
            Self::SourceNotFound => "transfer_source_not_found",
            Self::WorkerMismatch => "transfer_worker_mismatch",
            Self::MethodMismatch { .. } => "transfer_method_mismatch",
            Self::AlreadyConsumed => "transfer_grant_already_consumed",
            Self::Revoked => "transfer_grant_revoked",
            Self::Expired => "transfer_grant_expired",
            Self::PayloadTooLarge { .. } => "payload_too_large",
            Self::UnsupportedMediaType(_) => "unsupported_media_type",
            Self::Artifact(ArtifactError::NotFound) => "transfer_source_not_found",
            Self::Artifact(ArtifactError::Forbidden) => "transfer_forbidden",
            Self::Artifact(ArtifactError::Unauthorized) => "transfer_unauthorized",
            Self::Artifact(ArtifactError::Invalid(_)) => "invalid_transfer_request",
            Self::Artifact(ArtifactError::Storage(_)) => "artifact_storage_failed",
            Self::StorageUnavailable(_) => "artifact_storage_unavailable",
            Self::Internal(_) => "internal_error",
        }
    }
}

/// 解析受信传输授权的私有数据作用域；兼容原始 Key ID，无效引用拒绝，不授予执行权限。
pub fn principal_from_grant_field(raw: &str) -> Result<DataPrincipal, TransferServiceError> {
    if raw.starts_with("cli:") {
        return DataPrincipal::from_cli_key(raw).ok_or_else(|| {
            TransferServiceError::InvalidInput("invalid CLI transfer principal".into())
        });
    }
    let trimmed = raw.trim();
    let api_key_id = trimmed.strip_prefix("api-key:").unwrap_or(trimmed).trim();
    if api_key_id.is_empty() || api_key_id == "anonymous" {
        return Err(TransferServiceError::InvalidInput(
            "transfer grant principal is missing or invalid".to_owned(),
        ));
    }
    Ok((*Principal::new(api_key_id)).clone())
}

#[derive(Clone)]
pub struct WorkerTransferService {
    storage: DynWorkerStorage,
    artifact_store: Option<Arc<dyn ArtifactStore>>,
    ephemeral_store: EphemeralTransferStore,
    orphan_cleaner: Arc<ArcSwap<Arc<dyn OrphanEphemeralFileCleaner>>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl fmt::Debug for WorkerTransferService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerTransferService")
            .field("has_artifact_store", &self.artifact_store.is_some())
            .field("ephemeral_store", &self.ephemeral_store)
            .finish()
    }
}

impl WorkerTransferService {
    pub fn new(
        storage: DynWorkerStorage,
        artifact_store: Option<Arc<dyn ArtifactStore>>,
        ephemeral_store: EphemeralTransferStore,
        orphan_cleaner: Arc<ArcSwap<Arc<dyn OrphanEphemeralFileCleaner>>>,
    ) -> Self {
        Self {
            storage,
            artifact_store,
            ephemeral_store,
            orphan_cleaner,
            clock: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    pub fn ephemeral_store(&self) -> &EphemeralTransferStore {
        &self.ephemeral_store
    }

    async fn load_artifact_settings(&self) -> Result<ArtifactSettings, TransferServiceError> {
        let raw = self
            .storage
            .settings()
            .get("artifact_settings")
            .await
            .map_err(|e| TransferServiceError::Internal(e.to_string()))?;
        ArtifactSettings::parse_json(raw.as_deref()).map_err(TransferServiceError::from)
    }

    fn validate_ttl(ttl_ms: Option<i64>) -> Result<i64, TransferServiceError> {
        let max_ttl = i64::try_from(TRANSFER_GRANT_TTL_MS).unwrap_or(900_000);
        let ttl = ttl_ms.unwrap_or(max_ttl);
        if ttl <= 0 || ttl > max_ttl {
            return Err(TransferServiceError::InvalidInput(format!(
                "transfer grant ttl_ms must be between 1 and {max_ttl}"
            )));
        }
        Ok(ttl)
    }

    pub async fn issue_download_grant(
        &self,
        req: IssueDownloadGrantRequest,
    ) -> Result<IssuedWorkerDownloadGrant, TransferServiceError> {
        let worker_id = req.worker_id.trim().to_owned();
        let task_id = req.task_id.trim().to_owned();
        if worker_id.is_empty() || task_id.is_empty() {
            return Err(TransferServiceError::InvalidInput(
                "worker_id and task_id must not be empty".to_owned(),
            ));
        }
        let ttl_ms = Self::validate_ttl(req.ttl_ms)?;
        let now_ms = self.now_ms();

        match req.source {
            DownloadTransferSource::Artifact { artifact_id } => {
                let principal_raw = req.principal.as_deref().ok_or_else(|| {
                    TransferServiceError::InvalidInput(
                        "principal is required for artifact download grants".to_owned(),
                    )
                })?;
                let principal = principal_from_grant_field(principal_raw)?;
                let store = self.artifact_store.as_ref().ok_or_else(|| {
                    TransferServiceError::StorageUnavailable(
                        "artifact storage is unavailable".to_owned(),
                    )
                })?;
                let art_id = ArtifactId::new(&artifact_id);
                let settings = self.load_artifact_settings().await?;
                let lifetime = Duration::from_millis(ttl_ms as u64);

                if let Some(presigned) = store
                    .presign_worker_download(&principal, &art_id, lifetime, &settings)
                    .await?
                {
                    let expires_in_ms = u64::try_from(presigned.expires_at.saturating_sub(now_ms))
                        .unwrap_or(1)
                        .max(1);
                    return Ok(IssuedWorkerDownloadGrant {
                        grant: TransferGrant {
                            url: presigned.url,
                            method: TransferMethod::Get,
                            auth_mode: TransferAuthMode::PresignedUrl,
                            expires_in_ms,
                            expires_at_unix_ms: Some(presigned.expires_at),
                            expected_sha256: req.expected_sha256,
                            max_bytes: Some(presigned.artifact.size),
                            allowed_mime_prefixes: Vec::new(),
                        },
                        token_hash: None,
                        raw_token: None,
                    });
                }

                let meta = match store.inspect_metadata(&principal, &art_id).await? {
                    Some(meta) => {
                        store
                            .extend_retention(&principal, &art_id, lifetime)
                            .await?;
                        meta
                    }
                    None => {
                        let reader = store.open(&principal, &art_id).await?;
                        store
                            .extend_retention(&principal, &art_id, lifetime)
                            .await?;
                        reader.artifact
                    }
                };

                let issued = self
                    .storage
                    .workers()
                    .issue_transfer_grant(
                        IssueTransferGrant::Download {
                            worker_id,
                            task_id,
                            principal: Some(principal.continuation_key()),
                            source: DownloadTransferSource::Artifact { artifact_id },
                            ttl_ms,
                        },
                        now_ms,
                    )
                    .await
                    .map_err(|e| TransferServiceError::InvalidInput(e.to_string()))?;

                let url = format!(
                    "{WORKER_TRANSFERS_PATH_PREFIX}{}",
                    issued.token.expose_secret()
                );
                Ok(IssuedWorkerDownloadGrant {
                    grant: TransferGrant {
                        url,
                        method: TransferMethod::Get,
                        auth_mode: TransferAuthMode::WorkerBearer,
                        expires_in_ms: ttl_ms as u64,
                        expires_at_unix_ms: Some(issued.record.expires_at),
                        expected_sha256: req.expected_sha256,
                        max_bytes: Some(meta.size),
                        allowed_mime_prefixes: Vec::new(),
                    },
                    token_hash: Some(issued.record.token_hash),
                    raw_token: Some(issued.token),
                })
            }
            DownloadTransferSource::EphemeralFile { ephemeral_key } => {
                let meta = self
                    .ephemeral_store
                    .inspect(&ephemeral_key)
                    .await
                    .map_err(|err| match err {
                        EphemeralStoreError::NotFound => TransferServiceError::SourceNotFound,
                        EphemeralStoreError::InvalidKey(k) => TransferServiceError::InvalidInput(
                            format!("invalid ephemeral_key: {k}"),
                        ),
                        other => TransferServiceError::Internal(other.to_string()),
                    })?;

                let expected_sha256 = req.expected_sha256.or(meta.sha256);
                let issued = self
                    .storage
                    .workers()
                    .issue_transfer_grant(
                        IssueTransferGrant::Download {
                            worker_id,
                            task_id,
                            principal: req.principal,
                            source: DownloadTransferSource::EphemeralFile { ephemeral_key },
                            ttl_ms,
                        },
                        now_ms,
                    )
                    .await
                    .map_err(|e| TransferServiceError::InvalidInput(e.to_string()))?;

                let url = format!(
                    "{WORKER_TRANSFERS_PATH_PREFIX}{}",
                    issued.token.expose_secret()
                );
                Ok(IssuedWorkerDownloadGrant {
                    grant: TransferGrant {
                        url,
                        method: TransferMethod::Get,
                        auth_mode: TransferAuthMode::WorkerBearer,
                        expires_in_ms: ttl_ms as u64,
                        expires_at_unix_ms: Some(issued.record.expires_at),
                        expected_sha256,
                        max_bytes: Some(meta.size_bytes),
                        allowed_mime_prefixes: Vec::new(),
                    },
                    token_hash: Some(issued.record.token_hash),
                    raw_token: Some(issued.token),
                })
            }
        }
    }

    pub async fn issue_upload_grant(
        &self,
        req: IssueUploadGrantRequest,
    ) -> Result<IssuedWorkerUploadGrant, TransferServiceError> {
        let worker_id = req.worker_id.trim().to_owned();
        let task_id = req.task_id.trim().to_owned();
        if worker_id.is_empty() || task_id.is_empty() {
            return Err(TransferServiceError::InvalidInput(
                "worker_id and task_id must not be empty".to_owned(),
            ));
        }
        let principal = principal_from_grant_field(&req.principal)?;
        let ttl_ms = Self::validate_ttl(req.ttl_ms)?;
        let max_cap = MAX_TRANSFER_OBJECT_BYTES.min(MAX_ARTIFACT_BYTES);
        let max_bytes = req.max_bytes.unwrap_or(max_cap);
        if max_bytes == 0 || max_bytes > max_cap {
            return Err(TransferServiceError::InvalidInput(format!(
                "upload grant max_bytes must be between 1 and {max_cap}"
            )));
        }

        let now_ms = self.now_ms();
        let issued = self
            .storage
            .workers()
            .issue_transfer_grant(
                IssueTransferGrant::Upload {
                    worker_id,
                    task_id,
                    principal: principal.continuation_key(),
                    max_bytes,
                    allowed_mime_prefixes: req.allowed_mime_prefixes.clone(),
                    ttl_ms,
                },
                now_ms,
            )
            .await
            .map_err(|e| TransferServiceError::InvalidInput(e.to_string()))?;

        let url = format!(
            "{WORKER_TRANSFERS_PATH_PREFIX}{}",
            issued.token.expose_secret()
        );
        Ok(IssuedWorkerUploadGrant {
            grant: TransferGrant {
                url,
                method: TransferMethod::Put,
                auth_mode: TransferAuthMode::WorkerBearer,
                expires_in_ms: ttl_ms as u64,
                expires_at_unix_ms: Some(issued.record.expires_at),
                expected_sha256: None,
                max_bytes: Some(max_bytes),
                allowed_mime_prefixes: req.allowed_mime_prefixes,
            },
            token_hash: issued.record.token_hash,
            raw_token: issued.token,
        })
    }

    pub async fn authorize_download(
        &self,
        raw_token: &str,
        authenticated_worker_id: &str,
    ) -> Result<AuthorizedTransferDownload, TransferServiceError> {
        let raw_token = raw_token.trim();
        if raw_token.is_empty() {
            return Err(TransferServiceError::NotFound);
        }
        let Some(record) = self
            .storage
            .workers()
            .get_transfer_grant_by_token(raw_token)
            .await
            .map_err(|e| TransferServiceError::Internal(e.to_string()))?
        else {
            return Err(TransferServiceError::NotFound);
        };

        if record.worker_id != authenticated_worker_id {
            return Err(TransferServiceError::WorkerMismatch);
        }
        if record.direction != TransferDirection::Download {
            return Err(TransferServiceError::MethodMismatch { allowed: "PUT" });
        }
        match record.status {
            TransferGrantStatus::Active => {}
            TransferGrantStatus::Revoked => return Err(TransferServiceError::Revoked),
            TransferGrantStatus::Consumed => return Err(TransferServiceError::AlreadyConsumed),
        }
        if self.now_ms() >= record.expires_at {
            return Err(TransferServiceError::Expired);
        }
        let Some(source) = record.source.clone() else {
            return Err(TransferServiceError::Internal(
                "download grant missing transfer source".to_owned(),
            ));
        };
        Ok(AuthorizedTransferDownload { record, source })
    }

    pub async fn authorize_upload(
        &self,
        raw_token: &str,
        authenticated_worker_id: &str,
    ) -> Result<AuthorizedTransferUpload, TransferServiceError> {
        let raw_token = raw_token.trim();
        if raw_token.is_empty() {
            return Err(TransferServiceError::NotFound);
        }
        let Some(record) = self
            .storage
            .workers()
            .get_transfer_grant_by_token(raw_token)
            .await
            .map_err(|e| TransferServiceError::Internal(e.to_string()))?
        else {
            return Err(TransferServiceError::NotFound);
        };

        if record.worker_id != authenticated_worker_id {
            return Err(TransferServiceError::WorkerMismatch);
        }
        if record.direction != TransferDirection::Upload {
            return Err(TransferServiceError::MethodMismatch { allowed: "GET" });
        }
        match record.status {
            TransferGrantStatus::Active => {}
            TransferGrantStatus::Consumed => return Err(TransferServiceError::AlreadyConsumed),
            TransferGrantStatus::Revoked => return Err(TransferServiceError::Revoked),
        }
        if self.now_ms() >= record.expires_at {
            return Err(TransferServiceError::Expired);
        }

        let max_cap = MAX_TRANSFER_OBJECT_BYTES.min(MAX_ARTIFACT_BYTES);
        let effective_max_bytes = record.max_bytes.unwrap_or(max_cap).min(max_cap);
        let principal = principal_from_grant_field(record.principal.as_deref().unwrap_or(""))?;
        let allowed_mime_prefixes = record.allowed_mime_prefixes.clone().unwrap_or_default();

        Ok(AuthorizedTransferUpload {
            record,
            principal,
            effective_max_bytes,
            allowed_mime_prefixes,
        })
    }

    pub async fn commit_upload(
        &self,
        auth: &AuthorizedTransferUpload,
        declared_mime: &str,
        size_bytes: u64,
        artifact_sha256: String,
        stream: ArtifactByteStream,
        retention: Duration,
    ) -> Result<TransferUploadResponse, TransferServiceError> {
        let store = self.artifact_store.as_ref().ok_or_else(|| {
            TransferServiceError::StorageUnavailable("artifact storage is unavailable".to_owned())
        })?;
        let artifact = store
            .ingest(
                &auth.principal,
                declared_mime,
                Some(size_bytes),
                stream,
                retention,
            )
            .await?;

        let upload_receipt = new_uuid_v7();
        let now_ms = self.now_ms();
        let consumed = self
            .storage
            .workers()
            .consume_upload_transfer_grant(
                &auth.record.token_hash,
                &auth.record.worker_id,
                &upload_receipt,
                Some(artifact.id.as_str()),
                now_ms,
            )
            .await
            .map_err(|e| TransferServiceError::Internal(e.to_string()))?;

        if consumed.is_none() {
            if let Ok(Some(latest)) = self
                .storage
                .workers()
                .get_transfer_grant_by_hash(&auth.record.token_hash)
                .await
            {
                match latest.status {
                    TransferGrantStatus::Consumed => {
                        return Err(TransferServiceError::AlreadyConsumed);
                    }
                    TransferGrantStatus::Revoked => return Err(TransferServiceError::Revoked),
                    TransferGrantStatus::Active => {}
                }
            }
            return Err(TransferServiceError::Expired);
        }

        Ok(TransferUploadResponse {
            upload_receipt: UploadReceipt::new(upload_receipt),
            artifact_sha256,
            size_bytes: artifact.size,
            mime_type: declared_mime.to_owned(),
        })
    }

    /// Revokes all active transfer grants for `(worker_id, task_id)` and immediately
    /// deletes any associated request-scoped ephemeral files.
    pub async fn revoke_task_grants(
        &self,
        worker_id: &str,
        task_id: &str,
    ) -> anyhow::Result<TransferGrantSweepResult> {
        let res = self
            .storage
            .workers()
            .revoke_transfer_grants_for_task(worker_id, task_id)
            .await?;
        let cleaner = Arc::clone(self.orphan_cleaner.load().as_ref());
        for key in &res.ephemeral_keys {
            if let Err(err) = self.ephemeral_store.delete_key(key).await {
                tracing::warn!(
                    ephemeral_key = %key,
                    error = %err,
                    "failed to remove ephemeral transfer file on task completion"
                );
            }
            if let Err(err) = cleaner.delete_ephemeral_file(key).await {
                tracing::warn!(
                    ephemeral_key = %key,
                    error = %err,
                    "orphan cleaner failed on task completion"
                );
            }
        }
        Ok(res)
    }
}

/// Parses an HTTP `Content-Type` value for raw binary upload, returning `(raw_trimmed, lower_essence)`.
pub fn parse_upload_content_type(
    raw: Option<&str>,
) -> Result<(String, String), TransferServiceError> {
    let raw = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            TransferServiceError::UnsupportedMediaType(
                "Content-Type header is required and must be the MIME type of the uploaded file"
                    .to_owned(),
            )
        })?;
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(TransferServiceError::InvalidInput(
            "Content-Type contains invalid control characters".to_owned(),
        ));
    }
    let essence = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let Some((major, minor)) = essence.split_once('/') else {
        return Err(TransferServiceError::InvalidInput(
            "Content-Type must be a valid type/subtype MIME media type".to_owned(),
        ));
    };
    if major.is_empty()
        || minor.is_empty()
        || major.contains(char::is_whitespace)
        || minor.contains(char::is_whitespace)
        || minor.contains('/')
    {
        return Err(TransferServiceError::InvalidInput(
            "Content-Type must be a valid type/subtype MIME media type".to_owned(),
        ));
    }
    if essence == "application/x-www-form-urlencoded" || essence.starts_with("multipart/") {
        return Err(TransferServiceError::UnsupportedMediaType(
            "Content-Type must be the raw file MIME type; multipart/* and application/x-www-form-urlencoded are not accepted".to_owned(),
        ));
    }
    Ok((raw.to_owned(), essence))
}

pub fn mime_matches_allowed_prefixes(essence: &str, allowed_prefixes: &[String]) -> bool {
    if allowed_prefixes.is_empty() {
        return true;
    }
    allowed_prefixes.iter().any(|pattern| {
        let p = pattern.trim().to_ascii_lowercase();
        if p.is_empty() {
            return false;
        }
        if p == "*" || p == "*/*" {
            return true;
        }
        if p.ends_with('/') {
            essence.starts_with(&p)
        } else if let Some(prefix) = p.strip_suffix('*') {
            essence.starts_with(prefix)
        } else {
            essence == p
        }
    })
}

/// Incremental UTF-8 validator handling multi-byte code points split across stream chunks.
#[derive(Default)]
pub struct Utf8StreamValidator {
    pending: [u8; 4],
    pending_len: usize,
    valid: bool,
    contains_nul: bool,
}

impl Utf8StreamValidator {
    pub fn new() -> Self {
        Self {
            pending: [0; 4],
            pending_len: 0,
            valid: true,
            contains_nul: false,
        }
    }

    pub fn update(&mut self, mut chunk: &[u8]) {
        if !self.contains_nul && chunk.contains(&0) {
            self.contains_nul = true;
        }
        if !self.valid || chunk.is_empty() {
            return;
        }

        if self.pending_len > 0 {
            let need = expected_utf8_len(self.pending[0]);
            if need == 0 {
                self.valid = false;
                return;
            }
            let take = (need - self.pending_len).min(chunk.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&chunk[..take]);
            self.pending_len += take;
            chunk = &chunk[take..];
            if self.pending_len == need {
                if std::str::from_utf8(&self.pending[..self.pending_len]).is_err() {
                    self.valid = false;
                    return;
                }
                self.pending_len = 0;
            } else {
                return;
            }
        }

        match std::str::from_utf8(chunk) {
            Ok(_) => {}
            Err(err) => {
                if err.error_len().is_some() {
                    self.valid = false;
                } else {
                    let tail = &chunk[err.valid_up_to()..];
                    self.pending[..tail.len()].copy_from_slice(tail);
                    self.pending_len = tail.len();
                }
            }
        }
    }

    pub fn finish(&self) -> (bool, bool) {
        (self.valid && self.pending_len == 0, self.contains_nul)
    }
}

fn expected_utf8_len(first_byte: u8) -> usize {
    if first_byte < 0x80 {
        1
    } else if (first_byte & 0xE0) == 0xC0 {
        2
    } else if (first_byte & 0xF0) == 0xE0 {
        3
    } else if (first_byte & 0xF8) == 0xF0 {
        4
    } else {
        0
    }
}

fn utf8_prefix_str(prefix: &[u8]) -> &str {
    match std::str::from_utf8(prefix) {
        Ok(s) => s,
        Err(err) => std::str::from_utf8(&prefix[..err.valid_up_to()]).unwrap_or(""),
    }
}

/// Validates declared MIME against actual streamed magic bytes and text/UTF-8 structure.
pub fn validate_upload_magic_and_mime(
    essence: &str,
    prefix: &[u8],
    total_size: u64,
    utf8_valid: bool,
    contains_nul: bool,
) -> Result<(), TransferServiceError> {
    if let Some(sub) = essence.strip_prefix("audio/") {
        if matches!(sub, "pcm" | "l16") {
            if total_size == 0 {
                return Err(TransferServiceError::UnsupportedMediaType(format!(
                    "empty body is not valid for {essence}"
                )));
            }
            return Ok(());
        }
        let ok = match sub {
            "wav" | "x-wav" | "wave" | "vnd.wave" => {
                stravia_media::audio::bytes_match_mime("audio/wav", prefix)
            }
            "mpeg" | "mp3" => stravia_media::audio::bytes_match_mime("audio/mpeg", prefix),
            "flac" | "x-flac" => stravia_media::audio::bytes_match_mime("audio/flac", prefix),
            "ogg" => stravia_media::audio::bytes_match_mime("audio/ogg", prefix),
            "opus" => prefix.starts_with(b"OggS") || prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
            "aac" => {
                stravia_media::audio::bytes_match_mime("audio/aac", prefix)
                    || (prefix.len() >= 8 && &prefix[4..8] == b"ftyp")
            }
            "mp4" | "m4a" | "x-m4a" => prefix.len() >= 8 && &prefix[4..8] == b"ftyp",
            "aiff" | "x-aiff" => stravia_media::audio::bytes_match_mime("audio/aiff", prefix),
            "webm" => prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
            _ => {
                return Err(TransferServiceError::UnsupportedMediaType(format!(
                    "unsupported audio MIME type: {essence}"
                )));
            }
        };
        if !ok {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    if essence == "application/ogg" {
        if !prefix.starts_with(b"OggS") {
            return Err(TransferServiceError::UnsupportedMediaType(
                "uploaded file bytes do not match declared MIME type application/ogg".to_owned(),
            ));
        }
        return Ok(());
    }

    if let Some(sub) = essence.strip_prefix("image/") {
        let ok = match sub {
            "png" => prefix.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "jpeg" | "jpg" => prefix.starts_with(&[0xFF, 0xD8, 0xFF]),
            "webp" => prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WEBP",
            "gif" => prefix.starts_with(b"GIF87a") || prefix.starts_with(b"GIF89a"),
            "bmp" => prefix.starts_with(b"BM"),
            "tiff" => prefix.starts_with(b"II*\x00") || prefix.starts_with(b"MM\x00*"),
            "avif" | "heic" | "heif" => prefix.len() >= 8 && &prefix[4..8] == b"ftyp",
            "svg+xml" => {
                if utf8_valid && !contains_nul {
                    let s = utf8_prefix_str(prefix);
                    let trimmed = s.trim_start_matches('\u{FEFF}').trim_start();
                    trimmed.starts_with("<svg") || trimmed.starts_with("<?xml")
                } else {
                    false
                }
            }
            _ => {
                return Err(TransferServiceError::UnsupportedMediaType(format!(
                    "unsupported image MIME type: {essence}"
                )));
            }
        };
        if !ok {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    if let Some(sub) = essence.strip_prefix("video/") {
        let ok = match sub {
            "mp4" => prefix.len() >= 8 && &prefix[4..8] == b"ftyp",
            "webm" => prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
            _ => {
                return Err(TransferServiceError::UnsupportedMediaType(format!(
                    "unsupported video MIME type: {essence}"
                )));
            }
        };
        if !ok {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    if essence == "application/pdf" {
        if !prefix.starts_with(b"%PDF-") {
            return Err(TransferServiceError::UnsupportedMediaType(
                "uploaded file bytes do not match declared MIME type application/pdf".to_owned(),
            ));
        }
        return Ok(());
    }

    if essence == "application/json" || essence.ends_with("+json") {
        let json_prefix_ok = utf8_valid && !contains_nul && total_size > 0 && {
            let trimmed = utf8_prefix_str(prefix)
                .trim_start_matches('\u{FEFF}')
                .trim_start();
            trimmed.starts_with("true")
                || trimmed.starts_with("false")
                || trimmed.starts_with("null")
                || trimmed
                    .bytes()
                    .next()
                    .is_some_and(|b| matches!(b, b'{' | b'[' | b'"' | b'-' | b'0'..=b'9'))
        };
        if !json_prefix_ok {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    if essence.starts_with("text/") {
        if !utf8_valid || contains_nul {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes are not valid UTF-8 text for {essence}"
            )));
        }
        return Ok(());
    }

    if essence == "application/zip"
        || essence.starts_with("application/vnd.openxmlformats-officedocument.")
    {
        if !prefix.starts_with(b"PK\x03\x04") && !prefix.starts_with(b"PK\x05\x06") {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    if matches!(essence, "application/gzip" | "application/x-gzip") {
        if !prefix.starts_with(&[0x1F, 0x8B]) {
            return Err(TransferServiceError::UnsupportedMediaType(format!(
                "uploaded file bytes do not match declared MIME type {essence}"
            )));
        }
        return Ok(());
    }

    Ok(())
}

/// Parsed single-range HTTP byte interval `[start, end]` inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpByteRange {
    None,
    Ignored,
    Single { start: u64, end: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsatisfiableByteRange;

pub fn parse_http_byte_range(
    header_value: Option<&str>,
    total_size: u64,
) -> Result<HttpByteRange, UnsatisfiableByteRange> {
    let Some(raw) = header_value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(HttpByteRange::None);
    };
    let Some((unit, spec)) = raw.split_once('=') else {
        return Err(UnsatisfiableByteRange);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Ok(HttpByteRange::Ignored);
    }
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(UnsatisfiableByteRange);
    }
    // Multi-range requests are ignored per RFC 9110 §14.1.2 (serve 200 full body).
    if spec.contains(',') {
        return Ok(HttpByteRange::Ignored);
    }
    if total_size == 0 {
        return Err(UnsatisfiableByteRange);
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return Err(UnsatisfiableByteRange);
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        // Suffix byte range: bytes=-suffix
        if end_str.is_empty() || !end_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(UnsatisfiableByteRange);
        }
        let suffix: u64 = end_str.parse().map_err(|_| UnsatisfiableByteRange)?;
        if suffix == 0 {
            return Err(UnsatisfiableByteRange);
        }
        let start = total_size.saturating_sub(suffix);
        return Ok(HttpByteRange::Single {
            start,
            end: total_size - 1,
        });
    }

    if !start_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UnsatisfiableByteRange);
    }
    let start: u64 = start_str.parse().map_err(|_| UnsatisfiableByteRange)?;
    if start >= total_size {
        return Err(UnsatisfiableByteRange);
    }

    if end_str.is_empty() {
        return Ok(HttpByteRange::Single {
            start,
            end: total_size - 1,
        });
    }
    if !end_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UnsatisfiableByteRange);
    }
    let end: u64 = end_str.parse().map_err(|_| UnsatisfiableByteRange)?;
    if end < start {
        return Err(UnsatisfiableByteRange);
    }
    Ok(HttpByteRange::Single {
        start,
        end: end.min(total_size - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_byte_range_parsing_covers_all_forms() {
        assert_eq!(parse_http_byte_range(None, 100), Ok(HttpByteRange::None));
        assert_eq!(
            parse_http_byte_range(Some("bytes=0-9"), 100),
            Ok(HttpByteRange::Single { start: 0, end: 9 })
        );
        assert_eq!(
            parse_http_byte_range(Some("bytes=50-999"), 100),
            Ok(HttpByteRange::Single { start: 50, end: 99 })
        );
        assert_eq!(
            parse_http_byte_range(Some("bytes=80-"), 100),
            Ok(HttpByteRange::Single { start: 80, end: 99 })
        );
        assert_eq!(
            parse_http_byte_range(Some("bytes=-25"), 100),
            Ok(HttpByteRange::Single { start: 75, end: 99 })
        );
        assert_eq!(
            parse_http_byte_range(Some("bytes=-500"), 100),
            Ok(HttpByteRange::Single { start: 0, end: 99 })
        );
        assert_eq!(
            parse_http_byte_range(Some("items=0-5"), 100),
            Ok(HttpByteRange::Ignored)
        );
        assert!(parse_http_byte_range(Some("bytes=100-"), 100).is_err());
        assert!(parse_http_byte_range(Some("bytes=20-10"), 100).is_err());
        assert!(parse_http_byte_range(Some("bytes=-0"), 100).is_err());
        assert!(parse_http_byte_range(Some("bytes=0-0"), 0).is_err());
        assert!(parse_http_byte_range(Some("bytes=abc"), 100).is_err());
    }

    #[test]
    fn mime_prefix_and_magic_validation_rejects_forgeries() {
        assert!(mime_matches_allowed_prefixes("audio/wav", &[]));
        assert!(mime_matches_allowed_prefixes(
            "audio/wav",
            &["audio/".to_owned()]
        ));
        assert!(mime_matches_allowed_prefixes(
            "image/png",
            &["audio/".to_owned(), "image/png".to_owned()]
        ));
        assert!(!mime_matches_allowed_prefixes(
            "image/png-fake",
            &["image/png".to_owned()]
        ));
        assert!(!mime_matches_allowed_prefixes(
            "application/octet-stream",
            &["audio/".to_owned()]
        ));

        let png = b"\x89PNG\r\n\x1a\nrest";
        let wav = b"RIFF\x24\x00\x00\x00WAVEfmt ";
        let pdf = b"%PDF-1.7\n";
        assert!(
            validate_upload_magic_and_mime("image/png", png, png.len() as u64, false, false)
                .is_ok()
        );
        assert!(
            validate_upload_magic_and_mime("audio/wav", wav, wav.len() as u64, false, false)
                .is_ok()
        );
        assert!(
            validate_upload_magic_and_mime("application/pdf", pdf, pdf.len() as u64, false, false)
                .is_ok()
        );
        assert!(
            validate_upload_magic_and_mime("audio/wav", png, png.len() as u64, false, false)
                .is_err()
        );
        assert!(
            validate_upload_magic_and_mime("image/png", wav, wav.len() as u64, false, false)
                .is_err()
        );
        assert!(
            validate_upload_magic_and_mime("application/pdf", b"not-a-pdf", 9, true, false)
                .is_err()
        );
        assert!(
            validate_upload_magic_and_mime("application/json", br#"{"ok":true}"#, 11, true, false)
                .is_ok()
        );
        assert!(
            validate_upload_magic_and_mime("application/json", b"not json", 8, true, false)
                .is_err()
        );
        assert!(
            validate_upload_magic_and_mime("text/plain", b"hello\0world", 11, true, true).is_err()
        );
        assert!(
            validate_upload_magic_and_mime("audio/opus", b"OggS\x00\x02", 6, false, false).is_ok()
        );
    }

    #[test]
    fn utf8_stream_validator_handles_split_multibyte_chars() {
        let text = "你好世界-🦀";
        let bytes = text.as_bytes();
        let mut validator = Utf8StreamValidator::new();
        for b in bytes {
            validator.update(std::slice::from_ref(b));
        }
        assert_eq!(validator.finish(), (true, false));

        let mut bad = Utf8StreamValidator::new();
        bad.update(&[0xff, 0xfe]);
        assert_eq!(bad.finish(), (false, false));
    }
}
