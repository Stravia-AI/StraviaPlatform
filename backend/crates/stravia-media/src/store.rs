use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use sqlx::{PgPool, SqlitePool};
use tokio::io::AsyncReadExt;

use crate::documents::DocumentManifest;
use crate::host::MediaArtifactHost;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::{ArtifactError, ArtifactId, ArtifactRef, ArtifactSource};

pub const MEDIA_UNDERSTANDING_PROFILE_KEY: &str = "media-understanding:v1";

#[derive(Debug, Clone)]
pub struct MediaDerivative {
    pub derivative: ArtifactRef,
}

#[derive(Debug, Clone)]
pub enum ProfileDerivativeLookup {
    /// Cached compressed derivative artifact under `profile_key`.
    Derivative(ArtifactRef),
    /// Cached decision that the source artifact should be delivered untouched
    /// (persisted as `derivative_artifact_id == source_artifact_id`).
    KeepOriginal(ArtifactRef),
}

impl ProfileDerivativeLookup {
    pub fn artifact(&self) -> &ArtifactRef {
        match self {
            Self::Derivative(artifact) | Self::KeepOriginal(artifact) => artifact,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MediaStoreError {
    #[error("Media Artifact is unavailable")]
    Unavailable,
    #[error("Media Artifact exceeds its byte limit")]
    TooLarge,
    #[error("Media Derivative mapping is corrupt")]
    Corrupt,
    #[error("Media storage failed: {0}")]
    Storage(String),
}

enum MediaDatabase {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

pub struct MediaDerivativeStore {
    database: MediaDatabase,
    artifacts: Arc<dyn MediaArtifactHost>,
}

impl MediaDerivativeStore {
    pub fn sqlite(pool: SqlitePool, artifacts: Arc<dyn MediaArtifactHost>) -> Self {
        Self {
            database: MediaDatabase::Sqlite(pool),
            artifacts,
        }
    }

    pub fn postgres(pool: PgPool, artifacts: Arc<dyn MediaArtifactHost>) -> Self {
        Self {
            database: MediaDatabase::Postgres(pool),
            artifacts,
        }
    }

    pub async fn create_source(
        &self,
        principal: &Principal,
        mime_type: &str,
        bytes: Bytes,
        retention: Duration,
    ) -> Result<ArtifactRef, MediaStoreError> {
        self.artifacts
            .create_ready_bytes(principal, mime_type, bytes, retention)
            .await
            .map_err(MediaStoreError::from)
    }

    pub async fn inspect_artifact(
        &self,
        principal: &Principal,
        id: &ArtifactId,
    ) -> Result<ArtifactRef, MediaStoreError> {
        self.artifacts
            .open(principal, id)
            .await
            .map(|reader| reader.artifact)
            .map_err(MediaStoreError::from)
    }

    pub async fn read_artifact_bounded(
        &self,
        principal: &Principal,
        id: &ArtifactId,
        max_bytes: u64,
    ) -> Result<(ArtifactRef, Bytes), MediaStoreError> {
        let reader = self
            .artifacts
            .open(principal, id)
            .await
            .map_err(MediaStoreError::from)?;
        if reader.artifact.size == 0 || reader.artifact.size > max_bytes {
            return Err(MediaStoreError::TooLarge);
        }
        let ArtifactSource::LocalPath(path) = &reader.source else {
            return Err(MediaStoreError::Corrupt);
        };
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        let capacity = usize::try_from(reader.artifact.size).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        if bytes.len() as u64 > max_bytes {
            return Err(MediaStoreError::TooLarge);
        }
        if bytes.len() as u64 != reader.artifact.size {
            return Err(MediaStoreError::Corrupt);
        }
        Ok((reader.artifact, Bytes::from(bytes)))
    }

    /// 只读取开头至多 `len` 字节，用于校验容器魔数而不把整个大文件读入内存。
    pub async fn read_artifact_prefix(
        &self,
        principal: &Principal,
        id: &ArtifactId,
        len: usize,
    ) -> Result<(ArtifactRef, Vec<u8>), MediaStoreError> {
        let reader = self
            .artifacts
            .open(principal, id)
            .await
            .map_err(MediaStoreError::from)?;
        let ArtifactSource::LocalPath(path) = &reader.source else {
            return Err(MediaStoreError::Corrupt);
        };
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        let mut prefix = Vec::with_capacity(len);
        file.take(len as u64)
            .read_to_end(&mut prefix)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        Ok((reader.artifact, prefix))
    }

    pub async fn find_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<Option<MediaDerivative>, MediaStoreError> {
        Ok(self
            .find_verified_derivative(principal, source_id)
            .await?
            .map(|(derivative, _)| MediaDerivative { derivative }))
    }

    pub(crate) async fn find_verified_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<Option<(ArtifactRef, Option<DocumentManifest>)>, MediaStoreError> {
        self.artifacts
            .open(principal, source_id)
            .await
            .map_err(MediaStoreError::from)?;
        let Some(derivative_id) = self
            .mapped_derivative(principal, source_id, MEDIA_UNDERSTANDING_PROFILE_KEY)
            .await?
        else {
            return Ok(None);
        };
        self.verified_derivative(principal, &derivative_id)
            .await
            .map(Some)
    }

    /// Looks up a cached derivative or keep-original marker under a specific
    /// deterministic `profile_key` without reading image bytes on cache hit.
    pub async fn find_profile_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<Option<ProfileDerivativeLookup>, MediaStoreError> {
        let source_reader = self
            .artifacts
            .open(principal, source_id)
            .await
            .map_err(MediaStoreError::from)?;
        let Some(derivative_id) = self
            .mapped_derivative(principal, source_id, profile_key)
            .await?
        else {
            return Ok(None);
        };
        if derivative_id == *source_id {
            return Ok(Some(ProfileDerivativeLookup::KeepOriginal(
                source_reader.artifact,
            )));
        }
        let derivative = self
            .verified_profile_derivative(principal, &derivative_id, profile_key)
            .await?;
        Ok(Some(ProfileDerivativeLookup::Derivative(derivative)))
    }

    pub async fn get_or_create_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        bytes: Bytes,
        retention: Duration,
        derivative_mime: &str,
    ) -> Result<MediaDerivative, MediaStoreError> {
        if let Some(existing) = self.find_derivative(principal, source_id).await? {
            return Ok(existing);
        }
        self.artifacts
            .open(principal, source_id)
            .await
            .map_err(MediaStoreError::from)?;
        let retention = retention.max(
            self.remaining_source_retention(principal, source_id)
                .await?,
        );

        let candidate = self
            .artifacts
            .create_ready_bytes(principal, derivative_mime, bytes, retention)
            .await
            .map_err(MediaStoreError::from)?;
        let won = self
            .insert_mapping(
                principal,
                source_id,
                MEDIA_UNDERSTANDING_PROFILE_KEY,
                &candidate.id,
            )
            .await?;
        if won {
            return Ok(MediaDerivative {
                derivative: candidate,
            });
        }

        let derivative_id = self
            .mapped_derivative(principal, source_id, MEDIA_UNDERSTANDING_PROFILE_KEY)
            .await?
            .ok_or(MediaStoreError::Corrupt)?;
        let (derivative, _) = self.verified_derivative(principal, &derivative_id).await?;
        Ok(MediaDerivative { derivative })
    }

    /// Persists a compressed derivative for `(principal, source_id, profile_key)`
    /// or returns the winning cached entry on concurrent insertion.
    pub async fn get_or_create_profile_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
        bytes: Bytes,
        retention: Duration,
        derivative_mime: &str,
    ) -> Result<ProfileDerivativeLookup, MediaStoreError> {
        if let Some(existing) = self
            .find_profile_derivative(principal, source_id, profile_key)
            .await?
        {
            return Ok(existing);
        }
        self.artifacts
            .open(principal, source_id)
            .await
            .map_err(MediaStoreError::from)?;
        let retention = retention.max(
            self.remaining_source_retention(principal, source_id)
                .await?,
        );
        let candidate = self
            .artifacts
            .create_ready_bytes(principal, derivative_mime, bytes, retention)
            .await
            .map_err(MediaStoreError::from)?;
        if self
            .insert_mapping(principal, source_id, profile_key, &candidate.id)
            .await?
        {
            return Ok(ProfileDerivativeLookup::Derivative(candidate));
        }
        self.find_profile_derivative(principal, source_id, profile_key)
            .await?
            .ok_or(MediaStoreError::Corrupt)
    }

    /// Records that `source_id` should be delivered untouched for `profile_key`
    /// (for example when re-encoding does not shrink the image).
    pub async fn record_keep_original(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<ProfileDerivativeLookup, MediaStoreError> {
        let source_reader = self
            .artifacts
            .open(principal, source_id)
            .await
            .map_err(MediaStoreError::from)?;
        if self
            .insert_mapping(principal, source_id, profile_key, source_id)
            .await?
        {
            return Ok(ProfileDerivativeLookup::KeepOriginal(
                source_reader.artifact,
            ));
        }
        self.find_profile_derivative(principal, source_id, profile_key)
            .await?
            .ok_or(MediaStoreError::Corrupt)
    }

    async fn insert_mapping(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
        derivative_id: &ArtifactId,
    ) -> Result<bool, MediaStoreError> {
        // Artifact identity is content-addressed and shared, so the candidate
        // may already back the winner's or another source's mapping. A loser
        // never deletes it; unreferenced candidates are left to retention
        // cleanup.
        let created_at = chrono::Utc::now().timestamp_millis();
        let principal_key = principal.continuation_key();
        let rows_affected = match &self.database {
            MediaDatabase::Sqlite(pool) => {
                let mut connection = pool
                    .begin_write()
                    .await
                    .map_err(|error| MediaStoreError::Storage(error.to_string()))?;
                let result = sqlx::query(
                    "INSERT OR IGNORE INTO media_derivatives (principal, source_artifact_id, profile_key, derivative_artifact_id, created_at) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(&principal_key)
                .bind(source_id.as_str())
                .bind(profile_key)
                .bind(derivative_id.as_str())
                .bind(created_at)
                .execute(&mut *connection)
                .await
                .map_err(|error| MediaStoreError::Storage(error.to_string()))?;
                connection
                    .commit()
                    .await
                    .map_err(|error| MediaStoreError::Storage(error.to_string()))?;
                result.rows_affected()
            }
            MediaDatabase::Postgres(pool) => sqlx::query(
                "INSERT INTO media_derivatives (principal, source_artifact_id, profile_key, derivative_artifact_id, created_at) VALUES ($1, $2, $3, $4, $5) ON CONFLICT (principal, source_artifact_id, profile_key) DO NOTHING",
            )
            .bind(&principal_key)
            .bind(source_id.as_str())
            .bind(profile_key)
            .bind(derivative_id.as_str())
            .bind(created_at)
            .execute(pool)
            .await
            .map_err(|error| MediaStoreError::Storage(error.to_string()))?
            .rows_affected(),
        };
        Ok(rows_affected == 1)
    }

    pub async fn promote(
        &self,
        principal: &Principal,
        artifacts: &[ArtifactId],
        retention: Duration,
    ) -> Result<(), MediaStoreError> {
        self.artifacts
            .extend_retention(principal, artifacts, retention)
            .await
            .map_err(MediaStoreError::from)
    }

    pub(crate) async fn remaining_source_retention(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<Duration, MediaStoreError> {
        let principal_key = principal.continuation_key();
        let expires_at = match &self.database {
            MediaDatabase::Sqlite(pool) => {
                sqlx::query_scalar::<_, i64>(
                    "SELECT expires_at FROM artifacts WHERE id = ? AND principal = ? AND state = 'ready'",
                )
                .bind(source_id.as_str())
                .bind(&principal_key)
                .fetch_optional(pool)
                .await
            }
            MediaDatabase::Postgres(pool) => {
                sqlx::query_scalar::<_, i64>(
                    "SELECT expires_at FROM artifacts WHERE id = $1 AND principal = $2 AND state = 'ready'",
                )
                .bind(source_id.as_str())
                .bind(&principal_key)
                .fetch_optional(pool)
                .await
            }
        }
        .map_err(|error| {
            MediaStoreError::Storage(error.to_string())
        })?
        .ok_or(MediaStoreError::Unavailable)?;
        let remaining_ms = expires_at.saturating_sub(chrono::Utc::now().timestamp_millis());
        Ok(Duration::from_millis(
            u64::try_from(remaining_ms).unwrap_or_default(),
        ))
    }

    async fn mapped_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<Option<ArtifactId>, MediaStoreError> {
        let principal_key = principal.continuation_key();
        let id = match &self.database {
            MediaDatabase::Sqlite(pool) => {
                sqlx::query_scalar::<_, String>(
                    "SELECT derivative_artifact_id FROM media_derivatives WHERE principal = ? AND source_artifact_id = ? AND profile_key = ?",
                )
                .bind(&principal_key)
                .bind(source_id.as_str())
                .bind(profile_key)
                .fetch_optional(pool)
                .await
            }
            MediaDatabase::Postgres(pool) => {
                sqlx::query_scalar::<_, String>(
                    "SELECT derivative_artifact_id FROM media_derivatives WHERE principal = $1 AND source_artifact_id = $2 AND profile_key = $3",
                )
                .bind(&principal_key)
                .bind(source_id.as_str())
                .bind(profile_key)
                .fetch_optional(pool)
                .await
            }
        }
        .map_err(|error| MediaStoreError::Storage(error.to_string()))?;
        Ok(id.map(ArtifactId::new))
    }

    async fn verified_profile_derivative(
        &self,
        principal: &Principal,
        id: &ArtifactId,
        profile_key: &str,
    ) -> Result<ArtifactRef, MediaStoreError> {
        if profile_key == MEDIA_UNDERSTANDING_PROFILE_KEY {
            return self
                .verified_derivative(principal, id)
                .await
                .map(|(artifact, _)| artifact);
        }
        let artifact = self
            .inspect_artifact(principal, id)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        if artifact.size == 0 || artifact.mime_type != "image/jpeg" {
            return Err(MediaStoreError::Corrupt);
        }
        Ok(artifact)
    }

    async fn verified_derivative(
        &self,
        principal: &Principal,
        id: &ArtifactId,
    ) -> Result<(ArtifactRef, Option<DocumentManifest>), MediaStoreError> {
        let (artifact, bytes) = self
            .read_artifact_bounded(principal, id, super::MAX_DERIVATIVE_BYTES as u64)
            .await
            .map_err(|_| MediaStoreError::Corrupt)?;
        let manifest = match artifact.mime_type.as_str() {
            "image/jpeg" => {
                if image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).is_err() {
                    return Err(MediaStoreError::Corrupt);
                }
                None
            }
            mime if mime == crate::documents::DOCUMENT_MANIFEST_MIME => {
                let manifest = DocumentManifest::parse(&bytes)?;
                // A manifest is only trustworthy when every Artifact it
                // references is readable by this principal.
                for referenced in manifest.referenced_artifact_ids() {
                    self.inspect_artifact(principal, &referenced)
                        .await
                        .map_err(|_| MediaStoreError::Corrupt)?;
                }
                Some(manifest)
            }
            _ => return Err(MediaStoreError::Corrupt),
        };
        Ok((artifact, manifest))
    }
}

impl From<ArtifactError> for MediaStoreError {
    fn from(error: ArtifactError) -> Self {
        match error {
            ArtifactError::NotFound | ArtifactError::Forbidden | ArtifactError::Unauthorized => {
                Self::Unavailable
            }
            ArtifactError::Invalid(message) | ArtifactError::Storage(message) => {
                Self::Storage(message)
            }
        }
    }
}
