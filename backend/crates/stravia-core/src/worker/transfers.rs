use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::{
    ArtifactByteStream, ArtifactError, ArtifactId, ArtifactSettings, ArtifactStore,
    MAX_ARTIFACT_BYTES,
};
use stravia_worker_contract::{
    MAX_TRANSFER_OBJECT_BYTES, RedactedSecret, TRANSFER_GRANT_TTL_MS, TransferAuthMode,
    TransferGrant, TransferMethod, TransferUploadResponse, UploadReceipt,
    WORKER_TRANSFERS_PATH_PREFIX,
};

use crate::Gateway;
use crate::storage::DynStorage;
use crate::worker::crypto::new_uuid_v7;
use crate::worker::ephemeral_store::{EphemeralStoreError, EphemeralTransferStore};
use crate::worker::seams::OrphanEphemeralFileCleaner;
use crate::worker::types::{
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
    pub principal: Principal,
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

/// Normalizes either a raw API key id or a `api-key:<id>` continuation key into a [`Principal`].
pub fn principal_from_grant_field(raw: &str) -> Result<Principal, TransferServiceError> {
    let trimmed = raw.trim();
    let api_key_id = trimmed.strip_prefix("api-key:").unwrap_or(trimmed).trim();
    if api_key_id.is_empty() || api_key_id == "anonymous" {
        return Err(TransferServiceError::InvalidInput(
            "transfer grant principal is missing or invalid".to_owned(),
        ));
    }
    Ok(Principal::new(api_key_id))
}

#[derive(Clone)]
pub struct WorkerTransferService {
    storage: DynStorage,
    artifact_store: Option<Arc<dyn ArtifactStore>>,
    ephemeral_store: EphemeralTransferStore,
    orphan_cleaner: Arc<RwLock<Arc<dyn OrphanEphemeralFileCleaner>>>,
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
        storage: DynStorage,
        artifact_store: Option<Arc<dyn ArtifactStore>>,
        ephemeral_store: EphemeralTransferStore,
        orphan_cleaner: Arc<RwLock<Arc<dyn OrphanEphemeralFileCleaner>>>,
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
        Gateway::parse_artifact_settings(raw.as_deref()).map_err(TransferServiceError::from)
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
                            principal: Some(principal.api_key_id().to_owned()),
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
                    principal: principal.api_key_id().to_owned(),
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
        let cleaner = self.orphan_cleaner.read().clone();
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
    use std::collections::HashMap;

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

    async fn spawn_mock_s3_server(
        objects: Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>>,
    ) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let objects = Arc::clone(&objects);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let mut lines = header_str.split("\r\n");
                    let request_line = lines.next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let raw_target = parts.next().unwrap_or("/");
                    let path = raw_target.split('?').next().unwrap_or("/");
                    let query = raw_target.split('?').nth(1).unwrap_or("");

                    let mut content_length = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < header_end + content_length {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = &buf[header_end..buf.len().min(header_end + content_length)];

                    // Require AWS SigV4 query parameters on both PUT and GET.
                    if !query.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256")
                        || !query.contains("X-Amz-Signature=")
                        || !query.contains("X-Amz-Credential=")
                    {
                        let _ = stream
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    }

                    if method == "PUT" {
                        objects.lock().insert(path.to_owned(), body.to_vec());
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nETag: \"mock-etag\"\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                    } else if method == "GET" {
                        let found = objects.lock().get(path).cloned();
                        match found {
                            Some(data) => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
                                    data.len()
                                );
                                let _ = stream.write_all(head.as_bytes()).await;
                                let _ = stream.write_all(&data).await;
                            }
                            None => {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                                    )
                                    .await;
                            }
                        }
                    } else {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                    }
                });
            }
        });
        Ok((format!("http://{addr}"), handle))
    }

    #[tokio::test]
    async fn s3_presigned_download_grant_and_fallback_modes() -> anyhow::Result<()> {
        use crate::agent::LocalArtifactStore;
        use crate::storage::SqliteStorage;
        use crate::storage::traits::Storage;
        use crate::worker::CreateWorker;
        use crate::worker::seams::LocalEphemeralTransferCleaner;
        use stravia_runtime_contract::artifact::{ArtifactS3Settings, ArtifactSettings};
        use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

        let objects = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let (endpoint, s3_task) = spawn_mock_s3_server(Arc::clone(&objects)).await?;

        let dir = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
        let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::from_pool(pool.clone()));
        let artifact_store: Arc<dyn ArtifactStore> = Arc::new(LocalArtifactStore::sqlite(
            pool.clone(),
            dir.path().join("artifacts"),
        ));
        let ephemeral_store = EphemeralTransferStore::new(dir.path().join("worker-ephemeral"));
        let cleaner: Arc<RwLock<Arc<dyn OrphanEphemeralFileCleaner>>> =
            Arc::new(RwLock::new(Arc::new(LocalEphemeralTransferCleaner::new(
                ephemeral_store.root().to_path_buf(),
            ))));

        let service = WorkerTransferService::new(
            Arc::clone(&storage),
            Some(Arc::clone(&artifact_store)),
            ephemeral_store,
            cleaner,
        );

        let worker = storage
            .workers()
            .create_worker(CreateWorker {
                deployment_mode: DeploymentMode::Remote,
                name: "w-s3-test".to_owned(),
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Active,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await?;

        let owner = Principal::new("s3-worker-user");

        // 1. Ingest a local artifact first ("internal" backend).
        let local_art = artifact_store
            .ingest(
                &owner,
                "audio/wav",
                None,
                Box::pin(futures::stream::once(async {
                    Ok::<_, ArtifactError>(bytes::Bytes::from_static(b"RIFF\x04\x00\x00\x00WAVE"))
                })),
                Duration::from_secs(300),
            )
            .await?;

        // 2. Enable S3 + worker_s3_presigned_downloads and ingest an S3-backed artifact.
        let mut settings = ArtifactSettings {
            worker_s3_presigned_downloads: true,
            s3: Some(ArtifactS3Settings {
                endpoint: endpoint.clone(),
                region: "us-east-1".to_owned(),
                bucket: "test-bucket".to_owned(),
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
                session_token: None,
                credentials_expires_at: None,
            }),
            ..Default::default()
        };
        storage
            .settings()
            .set("artifact_settings", &serde_json::to_string(&settings)?)
            .await?;

        let s3_payload = b"RIFF\x10\x00\x00\x00WAVEfmt s3-audio-bytes";
        let s3_art = artifact_store
            .ingest(
                &owner,
                "audio/wav",
                None,
                Box::pin(futures::stream::once(async {
                    Ok::<_, ArtifactError>(bytes::Bytes::from_static(s3_payload))
                })),
                Duration::from_secs(300),
            )
            .await?;
        assert!(!objects.lock().is_empty());

        // Case A: flag enabled + S3 artifact -> PresignedUrl with SigV4 query & no bearer needed.
        let issued_presigned = service
            .issue_download_grant(IssueDownloadGrantRequest {
                worker_id: worker.id.clone(),
                task_id: "task-s3-1".to_owned(),
                principal: Some(owner.continuation_key()),
                source: DownloadTransferSource::Artifact {
                    artifact_id: s3_art.id.as_str().to_owned(),
                },
                expected_sha256: None,
                ttl_ms: None,
            })
            .await?;
        assert_eq!(
            issued_presigned.grant.auth_mode,
            TransferAuthMode::PresignedUrl
        );
        assert!(issued_presigned.raw_token.is_none());
        assert!(issued_presigned.token_hash.is_none());
        assert!(issued_presigned.grant.url.starts_with(&endpoint));
        assert!(
            issued_presigned
                .grant
                .url
                .contains("X-Amz-Algorithm=AWS4-HMAC-SHA256")
        );
        assert!(issued_presigned.grant.url.contains("X-Amz-Signature="));
        assert_eq!(
            issued_presigned.grant.max_bytes,
            Some(s3_payload.len() as u64)
        );

        // Direct HTTP GET without Authorization header fetches exact bytes from S3.
        let fetched = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .get(&issued_presigned.grant.url)
            .send()
            .await?;
        assert_eq!(fetched.status(), reqwest::StatusCode::OK);
        assert_eq!(fetched.bytes().await?.as_ref(), s3_payload);

        // Case B: local-disk artifact when worker_s3_presigned_downloads=true -> falls back to WorkerBearer.
        let issued_local = service
            .issue_download_grant(IssueDownloadGrantRequest {
                worker_id: worker.id.clone(),
                task_id: "task-s3-2".to_owned(),
                principal: Some(owner.api_key_id().to_owned()),
                source: DownloadTransferSource::Artifact {
                    artifact_id: local_art.id.as_str().to_owned(),
                },
                expected_sha256: None,
                ttl_ms: None,
            })
            .await?;
        assert_eq!(issued_local.grant.auth_mode, TransferAuthMode::WorkerBearer);
        assert!(
            issued_local
                .grant
                .url
                .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
        );
        assert!(issued_local.raw_token.is_some());

        // Case C: admin flag disabled even for S3 artifact -> falls back to WorkerBearer.
        settings.worker_s3_presigned_downloads = false;
        storage
            .settings()
            .set("artifact_settings", &serde_json::to_string(&settings)?)
            .await?;
        let issued_disabled = service
            .issue_download_grant(IssueDownloadGrantRequest {
                worker_id: worker.id.clone(),
                task_id: "task-s3-3".to_owned(),
                principal: Some(owner.continuation_key()),
                source: DownloadTransferSource::Artifact {
                    artifact_id: s3_art.id.as_str().to_owned(),
                },
                expected_sha256: None,
                ttl_ms: None,
            })
            .await?;
        assert_eq!(
            issued_disabled.grant.auth_mode,
            TransferAuthMode::WorkerBearer
        );
        assert!(
            issued_disabled
                .grant
                .url
                .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
        );

        // Case D: STS credentials expire in < 60s -> gracefully falls back to WorkerBearer.
        settings.worker_s3_presigned_downloads = true;
        settings.s3.as_mut().unwrap().credentials_expires_at =
            Some(chrono::Utc::now().timestamp_millis() + 30_000);
        storage
            .settings()
            .set("artifact_settings", &serde_json::to_string(&settings)?)
            .await?;
        let issued_short_creds = service
            .issue_download_grant(IssueDownloadGrantRequest {
                worker_id: worker.id.clone(),
                task_id: "task-s3-4".to_owned(),
                principal: Some(owner.continuation_key()),
                source: DownloadTransferSource::Artifact {
                    artifact_id: s3_art.id.as_str().to_owned(),
                },
                expected_sha256: None,
                ttl_ms: None,
            })
            .await?;
        assert_eq!(
            issued_short_creds.grant.auth_mode,
            TransferAuthMode::WorkerBearer
        );
        assert!(
            issued_short_creds
                .grant
                .url
                .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
        );

        s3_task.abort();
        Ok(())
    }
}
