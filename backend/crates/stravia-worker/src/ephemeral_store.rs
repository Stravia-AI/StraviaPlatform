use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_lc_rs::digest::{Context, SHA256};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use parking_lot::RwLock;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter, Take};

use crate::crypto::{hex_bytes, new_uuid_v7};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEphemeralFile {
    pub ephemeral_key: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralFileMetadata {
    pub ephemeral_key: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum EphemeralStoreError {
    #[error("invalid ephemeral transfer key: {0}")]
    InvalidKey(String),
    #[error("ephemeral transfer file not found")]
    NotFound,
    #[error("ephemeral transfer payload exceeds max {max_bytes} bytes")]
    PayloadTooLarge { max_bytes: u64 },
    #[error("ephemeral transfer stream error: {0}")]
    Stream(String),
    #[error("ephemeral transfer I/O failure: {0}")]
    Io(#[from] std::io::Error),
}

/// Drop guard ensuring any incomplete staging temp file is deleted if writing fails,
/// overflows, or is cancelled mid-stream.
pub struct EphemeralStagingGuard {
    path: PathBuf,
    armed: bool,
}

fn cleanup_result<T>(operation: &'static str, result: std::io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!(operation, kind = ?err.kind(), "ephemeral cleanup failed");
            }
            None
        }
    }
}

impl EphemeralStagingGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    pub async fn cleanup(&mut self) {
        self.armed = false;
        cleanup_result(
            "remove staging file",
            tokio::fs::remove_file(&self.path).await,
        );
    }
}

impl Drop for EphemeralStagingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let path = self.path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                cleanup_result("remove staging file", tokio::fs::remove_file(&path).await);
            });
        } else {
            cleanup_result("remove staging file", std::fs::remove_file(&path));
        }
    }
}

#[derive(Clone)]
struct CachedMeta {
    size_bytes: u64,
    sha256: String,
}

/// Request-scoped ephemeral file store completely isolated from `ArtifactStore`
/// and the `artifacts` database table.
///
/// Files live under `<data_root>/artifacts/worker-ephemeral/` as single normal path
/// components (`eph_<uuidv7>.bin`) so Ticket 03's `LocalEphemeralTransferCleaner`
/// can clean up orphaned files directly.
#[derive(Clone)]
pub struct EphemeralTransferStore {
    root: Arc<PathBuf>,
    meta_cache: Arc<RwLock<HashMap<String, CachedMeta>>>,
}

impl fmt::Debug for EphemeralTransferStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralTransferStore")
            .field("root", &self.root)
            .finish()
    }
}

impl EphemeralTransferStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Arc::new(root.into()),
            meta_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root.join(".staging")
    }

    pub fn resolve_key_path(&self, ephemeral_key: &str) -> Result<PathBuf, EphemeralStoreError> {
        if ephemeral_key.is_empty() || ephemeral_key.starts_with('.') {
            return Err(EphemeralStoreError::InvalidKey(ephemeral_key.to_owned()));
        }
        let rel = Path::new(ephemeral_key);
        let mut components = rel.components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(single)), None) => Ok(self.root.join(single)),
            _ => Err(EphemeralStoreError::InvalidKey(ephemeral_key.to_owned())),
        }
    }

    pub async fn create_staging_file(
        &self,
    ) -> Result<(EphemeralStagingGuard, tokio::fs::File), EphemeralStoreError> {
        let staging_dir = self.staging_dir();
        tokio::fs::create_dir_all(&staging_dir).await?;
        let tmp_path = staging_dir.join(format!("stg_{}.tmp", new_uuid_v7()));
        let file = tokio::fs::File::create(&tmp_path).await?;
        Ok((EphemeralStagingGuard::new(tmp_path), file))
    }

    pub async fn commit_staging_file(
        &self,
        guard: &mut EphemeralStagingGuard,
        size_bytes: u64,
        sha256: String,
    ) -> Result<StoredEphemeralFile, EphemeralStoreError> {
        tokio::fs::create_dir_all(&*self.root).await?;
        let ephemeral_key = format!("eph_{}.bin", new_uuid_v7());
        let final_path = self.resolve_key_path(&ephemeral_key)?;
        if let Err(err) = tokio::fs::rename(guard.path(), &final_path).await {
            guard.cleanup().await;
            return Err(EphemeralStoreError::Io(err));
        }
        guard.disarm();
        self.meta_cache.write().insert(
            ephemeral_key.clone(),
            CachedMeta {
                size_bytes,
                sha256: sha256.clone(),
            },
        );
        Ok(StoredEphemeralFile {
            ephemeral_key,
            size_bytes,
            sha256,
        })
    }

    pub async fn put_stream<S, E>(
        &self,
        stream: S,
        max_bytes: u64,
    ) -> Result<StoredEphemeralFile, EphemeralStoreError>
    where
        S: Stream<Item = Result<Bytes, E>>,
        E: fmt::Display,
    {
        tokio::pin!(stream);
        tokio::fs::create_dir_all(&*self.root).await?;
        let (mut guard, file) = self.create_staging_file().await?;
        let mut writer = BufWriter::new(file);
        let mut hasher = Context::new(&SHA256);
        let mut size_bytes = 0u64;

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    drop(writer);
                    guard.cleanup().await;
                    return Err(EphemeralStoreError::Stream(err.to_string()));
                }
            };
            let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            let next_size = size_bytes.checked_add(chunk_len);
            if next_size.is_none_or(|total| total > max_bytes) {
                drop(writer);
                guard.cleanup().await;
                return Err(EphemeralStoreError::PayloadTooLarge { max_bytes });
            }
            size_bytes = next_size.unwrap();
            hasher.update(&chunk);
            if let Err(err) = writer.write_all(&chunk).await {
                drop(writer);
                guard.cleanup().await;
                return Err(EphemeralStoreError::Io(err));
            }
        }

        if let Err(err) = writer.flush().await {
            drop(writer);
            guard.cleanup().await;
            return Err(EphemeralStoreError::Io(err));
        }
        drop(writer);

        let ephemeral_key = format!("eph_{}.bin", new_uuid_v7());
        let final_path = self.resolve_key_path(&ephemeral_key)?;
        if let Err(err) = tokio::fs::rename(guard.path(), &final_path).await {
            guard.cleanup().await;
            return Err(EphemeralStoreError::Io(err));
        }
        guard.disarm();

        let digest = hasher.finish();
        let sha256 = hex_bytes(digest.as_ref());
        self.meta_cache.write().insert(
            ephemeral_key.clone(),
            CachedMeta {
                size_bytes,
                sha256: sha256.clone(),
            },
        );

        Ok(StoredEphemeralFile {
            ephemeral_key,
            size_bytes,
            sha256,
        })
    }

    pub async fn put_bytes(
        &self,
        bytes: &[u8],
        max_bytes: u64,
    ) -> Result<StoredEphemeralFile, EphemeralStoreError> {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len > max_bytes {
            return Err(EphemeralStoreError::PayloadTooLarge { max_bytes });
        }
        let payload = Bytes::copy_from_slice(bytes);
        let stream = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(payload) });
        self.put_stream(stream, max_bytes).await
    }

    pub async fn inspect(
        &self,
        ephemeral_key: &str,
    ) -> Result<EphemeralFileMetadata, EphemeralStoreError> {
        let path = self.resolve_key_path(ephemeral_key)?;
        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.meta_cache.write().remove(ephemeral_key);
                return Err(EphemeralStoreError::NotFound);
            }
            Err(err) => return Err(EphemeralStoreError::Io(err)),
        };
        let size_bytes = meta.len();
        let sha256 = self
            .meta_cache
            .read()
            .get(ephemeral_key)
            .and_then(|cached| (cached.size_bytes == size_bytes).then(|| cached.sha256.clone()));
        Ok(EphemeralFileMetadata {
            ephemeral_key: ephemeral_key.to_owned(),
            size_bytes,
            sha256,
        })
    }

    pub async fn open_reader(
        &self,
        ephemeral_key: &str,
    ) -> Result<(tokio::fs::File, u64), EphemeralStoreError> {
        let path = self.resolve_key_path(ephemeral_key)?;
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.meta_cache.write().remove(ephemeral_key);
                return Err(EphemeralStoreError::NotFound);
            }
            Err(err) => return Err(EphemeralStoreError::Io(err)),
        };
        let meta = file.metadata().await?;
        Ok((file, meta.len()))
    }

    pub async fn open_range(
        &self,
        ephemeral_key: &str,
        start: u64,
        len: u64,
    ) -> Result<Take<tokio::fs::File>, EphemeralStoreError> {
        use tokio::io::AsyncReadExt;
        let (mut file, total_size) = self.open_reader(ephemeral_key).await?;
        if start > total_size || start.saturating_add(len) > total_size {
            return Err(EphemeralStoreError::InvalidKey(format!(
                "range {start}+{len} out of bounds for {total_size} bytes"
            )));
        }
        file.seek(std::io::SeekFrom::Start(start)).await?;
        Ok(file.take(len))
    }

    pub async fn delete_key(&self, ephemeral_key: &str) -> Result<(), EphemeralStoreError> {
        self.meta_cache.write().remove(ephemeral_key);
        let path = self.resolve_key_path(ephemeral_key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(EphemeralStoreError::Io(err)),
        }
    }

    /// Removes stale incomplete files in `.staging/` older than `max_age` and prunes
    /// metadata cache entries whose backing files have already been cleaned up.
    pub async fn sweep_stale_staging(&self, max_age: Duration) -> anyhow::Result<u64> {
        let mut removed = 0u64;
        let staging_dir = self.staging_dir();
        let cutoff = SystemTime::now().checked_sub(max_age);
        match tokio::fs::read_dir(&staging_dir).await {
            Ok(mut entries) => {
                while let Some(entry) = entries.next_entry().await? {
                    let Some(meta) =
                        cleanup_result("read staging metadata", entry.metadata().await)
                    else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    if let Some(cut) = cutoff
                        && cleanup_result("read staging mtime", meta.modified())
                            .is_some_and(|modified| modified <= cut)
                        && cleanup_result(
                            "remove stale file",
                            tokio::fs::remove_file(entry.path()).await,
                        )
                        .is_some()
                    {
                        removed += 1;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let cached_keys: Vec<String> = self.meta_cache.read().keys().cloned().collect();
        for key in cached_keys {
            if let Ok(path) = self.resolve_key_path(&key)
                && cleanup_result("check cached file", tokio::fs::try_exists(&path).await)
                    == Some(false)
            {
                self.meta_cache.write().remove(&key);
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;

    #[tokio::test]
    async fn put_stream_range_read_and_delete_roundtrip() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = EphemeralTransferStore::new(dir.path().join("worker-ephemeral"));
        let data = b"0123456789abcdef-ephemeral-audio";
        let stored = store.put_bytes(data, 1024).await?;
        assert_eq!(stored.size_bytes, data.len() as u64);
        assert_eq!(stored.sha256.len(), 64);

        let inspected = store.inspect(&stored.ephemeral_key).await?;
        assert_eq!(inspected.size_bytes, data.len() as u64);
        assert_eq!(inspected.sha256.as_deref(), Some(stored.sha256.as_str()));

        let mut ranged = store.open_range(&stored.ephemeral_key, 10, 6).await?;
        let mut buf = Vec::new();
        ranged.read_to_end(&mut buf).await?;
        assert_eq!(&buf, b"abcdef");

        store.delete_key(&stored.ephemeral_key).await?;
        assert!(matches!(
            store.open_reader(&stored.ephemeral_key).await,
            Err(EphemeralStoreError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn put_stream_overflow_and_error_clean_staging_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = EphemeralTransferStore::new(dir.path().join("worker-ephemeral"));

        let err = store.put_bytes(b"too-large-payload", 4).await.unwrap_err();
        assert!(matches!(
            err,
            EphemeralStoreError::PayloadTooLarge { max_bytes: 4 }
        ));

        let failing_stream = futures::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"hello")),
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "client dropped",
            )),
        ]);
        let err = store.put_stream(failing_stream, 1024).await.unwrap_err();
        assert!(matches!(err, EphemeralStoreError::Stream(_)));

        // Staging dir must be empty after cleanup.
        let mut entries = tokio::fs::read_dir(store.staging_dir()).await?;
        assert!(entries.next_entry().await?.is_none());

        // Path traversal keys must be rejected.
        for bad in ["", ".", "..", ".staging", "../escape", "a/b.bin"] {
            assert!(matches!(
                store.resolve_key_path(bad),
                Err(EphemeralStoreError::InvalidKey(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn staging_guard_cleans_on_drop_and_counts_only_successful_removals() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pending");
        std::fs::write(&path, b"partial")?;
        drop(EphemeralStagingGuard::new(path.clone()));
        assert!(!path.try_exists()?);
        assert!(cleanup_result("already removed", std::fs::remove_file(path)).is_none());
        assert!(cleanup_result("not a file", std::fs::remove_file(dir.path())).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn sweep_stale_staging_removes_expired_files_and_prunes_cache() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = EphemeralTransferStore::new(dir.path().join("worker-ephemeral"));
        let committed = store.put_bytes(b"committed-file", 1024).await?;

        tokio::fs::create_dir_all(store.staging_dir()).await?;
        let stale_path = store.staging_dir().join("stg_old.tmp");
        let fresh_path = store.staging_dir().join("stg_new.tmp");
        std::fs::write(&stale_path, b"stale")?;
        std::fs::write(&fresh_path, b"fresh")?;
        let old_time = std::fs::File::open(&stale_path)?;
        old_time.set_modified(SystemTime::now() - Duration::from_secs(3600))?;

        // Simulate external orphan cleanup of committed file; cache must prune on sweep.
        tokio::fs::remove_file(store.resolve_key_path(&committed.ephemeral_key)?).await?;

        let removed = store.sweep_stale_staging(Duration::from_secs(300)).await?;
        assert_eq!(removed, 1);
        assert!(!tokio::fs::try_exists(&stale_path).await?);
        assert!(tokio::fs::try_exists(&fresh_path).await?);
        assert!(matches!(
            store.inspect(&committed.ephemeral_key).await,
            Err(EphemeralStoreError::NotFound)
        ));
        Ok(())
    }
}
