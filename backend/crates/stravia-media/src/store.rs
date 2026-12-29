use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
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

#[async_trait::async_trait]
pub trait MediaMappings: Send + Sync {
    async fn publish(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
        target: &str,
    ) -> Result<bool, MediaStoreError>;
    async fn lookup(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
    ) -> Result<Option<String>, MediaStoreError>;
}

pub(crate) struct SourceLookup<T> {
    pub cached: Option<T>,
    expires_at: i64,
}

impl<T> SourceLookup<T> {
    pub fn remaining_retention(&self) -> Duration {
        let remaining_ms = self
            .expires_at
            .saturating_sub(chrono::Utc::now().timestamp_millis());
        Duration::from_millis(u64::try_from(remaining_ms).unwrap_or_default())
    }
}

pub struct MediaDerivativeStore {
    mappings: Arc<dyn MediaMappings>,
    artifacts: Arc<dyn MediaArtifactHost>,
}

impl MediaDerivativeStore {
    pub fn new(mappings: Arc<dyn MediaMappings>, artifacts: Arc<dyn MediaArtifactHost>) -> Self {
        Self {
            mappings,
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
            .cached
            .map(|(derivative, _)| MediaDerivative { derivative }))
    }

    pub(crate) async fn find_verified_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<SourceLookup<(ArtifactRef, Option<DocumentManifest>)>, MediaStoreError> {
        let expires_at = self.artifacts.open(principal, source_id).await?.expires_at;
        let cached = match self
            .mapped_derivative(principal, source_id, MEDIA_UNDERSTANDING_PROFILE_KEY)
            .await?
        {
            Some(id) => Some(self.verified_derivative(principal, &id).await?),
            None => None,
        };
        Ok(SourceLookup { cached, expires_at })
    }

    /// Looks up a cached derivative or keep-original marker under a specific
    /// deterministic `profile_key` without reading image bytes on cache hit.
    pub async fn find_profile_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<Option<ProfileDerivativeLookup>, MediaStoreError> {
        Ok(self
            .lookup_profile(principal, source_id, profile_key)
            .await?
            .cached)
    }

    async fn lookup_profile(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<SourceLookup<ProfileDerivativeLookup>, MediaStoreError> {
        // Only metadata escapes this scope. A derivative open must not wait for
        // a second connection while holding the source's physical read guard.
        let (artifact, expires_at) = {
            let source = self.artifacts.open(principal, source_id).await?;
            (source.artifact, source.expires_at)
        };
        let cached = match self
            .mapped_derivative(principal, source_id, profile_key)
            .await?
        {
            None => None,
            Some(id) if id == *source_id => Some(ProfileDerivativeLookup::KeepOriginal(artifact)),
            Some(id) => Some(ProfileDerivativeLookup::Derivative(
                self.verified_profile_derivative(principal, &id, profile_key)
                    .await?,
            )),
        };
        Ok(SourceLookup { cached, expires_at })
    }

    pub async fn get_or_create_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        bytes: Bytes,
        retention: Duration,
        derivative_mime: &str,
    ) -> Result<MediaDerivative, MediaStoreError> {
        let lookup = self.find_verified_derivative(principal, source_id).await?;
        if let Some((derivative, _)) = lookup.cached {
            return Ok(MediaDerivative { derivative });
        }
        let retention = retention.max(lookup.remaining_retention());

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
        let lookup = self
            .lookup_profile(principal, source_id, profile_key)
            .await?;
        if let Some(existing) = lookup.cached {
            return Ok(existing);
        }
        let retention = retention.max(lookup.remaining_retention());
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
        let artifact = self.inspect_artifact(principal, source_id).await?;
        if self
            .insert_mapping(principal, source_id, profile_key, source_id)
            .await?
        {
            return Ok(ProfileDerivativeLookup::KeepOriginal(artifact));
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
        self.mappings
            .publish(
                &principal.continuation_key(),
                source_id.as_str(),
                profile_key,
                derivative_id.as_str(),
            )
            .await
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

    async fn mapped_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
        profile_key: &str,
    ) -> Result<Option<ArtifactId>, MediaStoreError> {
        let id = self
            .mappings
            .lookup(
                &principal.continuation_key(),
                source_id.as_str(),
                profile_key,
            )
            .await?;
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
        Self::verify_profile_metadata(self.inspect_artifact(principal, id).await)
    }

    fn verify_profile_metadata(
        result: Result<ArtifactRef, MediaStoreError>,
    ) -> Result<ArtifactRef, MediaStoreError> {
        let artifact = result.map_err(|error| match error {
            MediaStoreError::Unavailable => MediaStoreError::Corrupt,
            other => other,
        })?;
        if artifact.size == 0 || artifact.mime_type != "image/jpeg" {
            return Err(MediaStoreError::Corrupt);
        }
        Ok(artifact)
    }

    fn derivative_error(error: MediaStoreError) -> MediaStoreError {
        match error {
            MediaStoreError::Storage(_) => error,
            MediaStoreError::Unavailable | MediaStoreError::TooLarge | MediaStoreError::Corrupt => {
                MediaStoreError::Corrupt
            }
        }
    }

    async fn verified_derivative(
        &self,
        principal: &Principal,
        id: &ArtifactId,
    ) -> Result<(ArtifactRef, Option<DocumentManifest>), MediaStoreError> {
        let (artifact, bytes) = self
            .read_artifact_bounded(principal, id, super::MAX_DERIVATIVE_BYTES as u64)
            .await
            .map_err(Self::derivative_error)?;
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
                        .map_err(Self::derivative_error)?;
                }
                Some(manifest)
            }
            _ => return Err(MediaStoreError::Corrupt),
        };
        Ok((artifact, manifest))
    }
}

#[test]
fn profile_metadata_distinguishes_storage_failure_from_corruption() {
    let verify = MediaDerivativeStore::verify_profile_metadata;
    let error = "pool timed out";
    assert!(
        matches!(verify(Err(MediaStoreError::Storage(error.into()))), Err(MediaStoreError::Storage(message)) if message == error)
    );
    assert!(matches!(
        verify(Err(MediaStoreError::Unavailable)),
        Err(MediaStoreError::Corrupt)
    ));
    for (size, mime_type) in [(0, "image/jpeg"), (1, "image/png")] {
        let artifact = ArtifactRef {
            id: ArtifactId::new("derivative"),
            size,
            mime_type: mime_type.into(),
        };
        assert!(matches!(
            verify(Ok(artifact)),
            Err(MediaStoreError::Corrupt)
        ));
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
