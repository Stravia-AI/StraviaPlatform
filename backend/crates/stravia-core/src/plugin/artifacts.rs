use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use stravia_runtime_contract::protocol::ir::canonical::{hash_bytes, hash_hex};
use stravia_vendor_runtime::{ComponentBytes, ComponentSource, SourceError};

pub(super) const MAX_COMPONENT_BYTES: usize = 64 * 1024 * 1024;

/// 安装记录只保存内容摘要，路径始终由实例目录派生，不接受包提供的文件名。
#[derive(Clone)]
pub(super) struct PluginArtifacts {
    directory: PathBuf,
    // Manager 与延迟加载来源共享此租约；任一实例仍在使用时禁止回收文件。
    _lifetime: Option<Arc<File>>,
}

/// 已安装组件的编译产物被释放后，按内容摘要重新读取并校验字节。
struct ArtifactSource {
    artifacts: PluginArtifacts,
    digest: String,
}

#[async_trait]
impl ComponentSource for ArtifactSource {
    async fn read(&self) -> Result<ComponentBytes, SourceError> {
        Ok(Box::new(self.artifacts.read(&self.digest).await?))
    }
}

impl PluginArtifacts {
    pub(super) fn new(plugin_directory: PathBuf) -> Self {
        Self {
            directory: plugin_directory.join("artifacts"),
            _lifetime: None,
        }
    }

    /// 在没有其他使用者时回收未安装的产物，然后持共享租约直至全部来源释放。
    /// 持久化安装也持此租约，因此扫描不会撞上 artifact 落盘到元数据提交之间的窗口。
    pub(super) async fn open(
        plugin_directory: PathBuf,
        store: &super::store::PluginStore,
    ) -> anyhow::Result<Self> {
        let mut artifacts = Self::new(plugin_directory);
        let directory = artifacts.directory.clone();
        let (file, exclusive) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            fs::create_dir_all(&directory).context("create plugin artifact directory")?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join(".lifetime.lock"))
                .context("open plugin artifact lifetime lock")?;
            match file.try_lock() {
                Ok(()) => Ok((file, true)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    file.lock_shared()
                        .context("wait for plugin artifact collection")?;
                    Ok((file, false))
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    Err(error).context("lock plugin artifact collection")
                }
            }
        })
        .await
        .context("plugin artifact lock worker failed")??;
        if exclusive {
            let retained = store
                .list()
                .await?
                .into_iter()
                .map(|record| record.digest)
                .collect();
            if let Err(error) = artifacts.prune_unused(retained).await {
                tracing::warn!(%error, "unused plugin artifact collection failed");
            }
            let file = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                file.unlock()
                    .context("release plugin artifact collection lock")?;
                file.lock_shared()
                    .context("retain plugin artifact lifetime lock")?;
                Ok(file)
            })
            .await
            .context("plugin artifact lifetime worker failed")??;
            artifacts._lifetime = Some(Arc::new(file));
        } else {
            artifacts._lifetime = Some(Arc::new(file));
        }
        Ok(artifacts)
    }

    async fn prune_unused(&self, retained: HashSet<String>) -> anyhow::Result<()> {
        let directory = self.directory.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut removed = 0usize;
            for entry in fs::read_dir(&directory).context("scan plugin artifacts")? {
                let entry = entry.context("read plugin artifact entry")?;
                let name = entry.file_name();
                let Some(digest) = name.to_str().and_then(|name| name.strip_suffix(".wasm")) else {
                    continue;
                };
                if digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    || retained.contains(digest)
                    || !entry
                        .file_type()
                        .context("inspect plugin artifact entry")?
                        .is_file()
                {
                    continue;
                }
                fs::remove_file(entry.path()).context("remove unused plugin artifact")?;
                removed += 1;
            }
            #[cfg(unix)]
            if removed > 0 {
                File::open(&directory)
                    .and_then(|directory| directory.sync_all())
                    .context("sync collected plugin artifact directory")?;
            }
            tracing::debug!(removed, "unused plugin artifact collection completed");
            Ok(())
        })
        .await
        .context("plugin artifact collection worker failed")?
    }

    pub(super) fn source(&self, digest: &str) -> Arc<dyn ComponentSource> {
        Arc::new(ArtifactSource {
            artifacts: self.clone(),
            digest: digest.to_owned(),
        })
    }

    fn path(&self, digest: &str) -> anyhow::Result<PathBuf> {
        ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid plugin artifact digest"
        );
        Ok(self.directory.join(format!("{digest}.wasm")))
    }

    /// 只检查文件存在且大小合规，不读取内容：恢复准入记录时用它保持"安装包
    /// 缺失即标记不可用"的启动行为；内容摘要在组件被装入时才校验。
    pub(super) async fn is_available(&self, digest: &str) -> bool {
        let Ok(path) = self.path(digest) else {
            return false;
        };
        tokio::fs::symlink_metadata(path)
            .await
            .is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata.len() > 0
                    && metadata.len() <= MAX_COMPONENT_BYTES as u64
            })
    }

    pub(super) async fn read(&self, digest: &str) -> anyhow::Result<Bytes> {
        let path = self.path(digest)?;
        let digest = digest.to_owned();
        tokio::task::spawn_blocking(move || {
            let metadata = fs::symlink_metadata(&path).context("inspect plugin artifact")?;
            ensure!(metadata.is_file(), "plugin artifact is not a regular file");
            ensure!(
                metadata.len() > 0 && metadata.len() <= MAX_COMPONENT_BYTES as u64,
                "plugin artifact size is invalid"
            );
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            File::open(&path)
                .context("open plugin artifact")?
                .take(MAX_COMPONENT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .context("read plugin artifact")?;
            ensure!(
                !bytes.is_empty() && bytes.len() <= MAX_COMPONENT_BYTES,
                "plugin artifact size is invalid"
            );
            ensure!(
                hash_hex(&hash_bytes(&bytes)) == digest,
                "plugin artifact digest mismatch"
            );
            Ok(Bytes::from(bytes))
        })
        .await
        .context("plugin artifact reader failed")?
    }

    /// 在提交安装元数据前落盘。相同内容复用文件；显式重装可以修复损坏的同摘要文件。
    pub(super) async fn store(&self, digest: &str, bytes: Bytes) -> anyhow::Result<()> {
        let destination = self.path(digest)?;
        let directory = self.directory.clone();
        let digest = digest.to_owned();
        tokio::task::spawn_blocking(move || {
            ensure!(
                !bytes.is_empty() && bytes.len() <= MAX_COMPONENT_BYTES,
                "plugin artifact size is invalid"
            );
            ensure!(
                hash_hex(&hash_bytes(&bytes)) == digest,
                "plugin artifact digest mismatch"
            );
            fs::create_dir_all(&directory).context("create plugin artifact directory")?;
            match fs::symlink_metadata(&destination) {
                Ok(metadata) if metadata.is_file() && metadata.len() == bytes.len() as u64 => {
                    if matches_file(&destination, &bytes)? {
                        return Ok(());
                    }
                }
                Ok(metadata) => {
                    ensure!(metadata.is_file(), "plugin artifact is not a regular file")
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("inspect installed plugin artifact"),
            }
            let temporary = directory.join(format!(
                ".install-{}.tmp",
                stravia_runtime_contract::identifier::new_id()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temporary)
                .context("create staged plugin artifact")?;
            let staged = StagedArtifact(temporary);
            file.write_all(&bytes)
                .context("write staged plugin artifact")?;
            file.sync_all().context("sync staged plugin artifact")?;
            drop(file);
            fs::rename(&staged.0, &destination).context("publish plugin artifact")?;
            #[cfg(unix)]
            File::open(&directory)
                .and_then(|directory| directory.sync_all())
                .context("sync plugin artifact directory")?;
            Ok(())
        })
        .await
        .context("plugin artifact writer failed")?
    }
}

fn matches_file(path: &std::path::Path, expected: &[u8]) -> anyhow::Result<bool> {
    let mut file = File::open(path).context("open installed plugin artifact")?;
    let mut buffer = [0_u8; 64 * 1024];
    for chunk in expected.chunks(buffer.len()) {
        let actual = &mut buffer[..chunk.len()];
        file.read_exact(actual)
            .context("read installed plugin artifact")?;
        if actual != chunk {
            return Ok(false);
        }
    }
    Ok(file
        .read(&mut buffer[..1])
        .context("finish reading installed plugin artifact")?
        == 0)
}

struct StagedArtifact(PathBuf);

impl Drop for StagedArtifact {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "failed to remove staged plugin artifact");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of(bytes: &[u8]) -> String {
        hash_hex(&hash_bytes(bytes))
    }

    #[tokio::test]
    async fn orphan_collection_preserves_installed_and_in_use_artifacts() -> anyhow::Result<()> {
        use crate::storage::Storage;
        let directory = tempfile::tempdir()?;
        let storage = crate::storage::MemoryStorage::new(vec![], vec![], vec![]);
        let store = storage.vendor_plugins();
        let artifacts = PluginArtifacts::open(directory.path().to_owned(), store).await?;
        let installed = Bytes::from_static(b"installed component");
        let installed_digest = digest_of(&installed);
        artifacts.store(&installed_digest, installed).await?;
        store
            .install(
                &super::super::store::InstalledPlugin {
                    vendor_id: "installed".into(),
                    version: "1.0.0".into(),
                    source: "local".into(),
                    descriptor: "{}".into(),
                    component: Bytes::new(),
                    digest: installed_digest.clone(),
                    revision: 1,
                    data_epoch: 1,
                    installed_at: 1,
                    origin: None,
                },
                None,
                &[],
            )
            .await?;
        let orphan = Bytes::from_static(b"released component");
        let orphan_digest = digest_of(&orphan);
        artifacts.store(&orphan_digest, orphan.clone()).await?;
        let source = artifacts.source(&orphan_digest);
        let orphan_path = artifacts.path(&orphan_digest)?;
        let installed_path = artifacts.path(&installed_digest)?;
        let staging = artifacts.directory.join(".install-active.tmp");
        let unrelated = artifacts.directory.join("unrelated.wasm");
        fs::write(&staging, b"active staging")?;
        fs::write(&unrelated, b"not a digest")?;
        #[cfg(unix)]
        let link = {
            let link = artifacts.path(&"f".repeat(64))?;
            std::os::unix::fs::symlink(&installed_path, &link)?;
            link
        };
        drop(artifacts);
        // 模拟另一个实例启动：旧来源仍能延迟加载，不能被“当前记录未引用”误删。
        let concurrent = PluginArtifacts::open(directory.path().to_owned(), store).await?;
        assert!(orphan_path.exists());
        let restored = source
            .read()
            .await
            .expect("restore component retained by active source");
        assert_eq!((*restored).as_ref(), orphan.as_ref());
        drop(concurrent);
        drop(source);
        let collected = PluginArtifacts::open(directory.path().to_owned(), store).await?;
        assert!(!orphan_path.exists());
        assert_eq!(
            collected.read(&installed_digest).await?.as_ref(),
            b"installed component"
        );
        assert!(staging.exists());
        assert!(unrelated.exists());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(link)?.file_type().is_symlink());
        Ok(())
    }

    #[tokio::test]
    async fn released_plugin_bytes_come_back_from_the_stored_artifact_only_when_intact() {
        let directory = tempfile::tempdir().expect("temp dir");
        let artifacts = PluginArtifacts::new(directory.path().to_owned());
        let component = Bytes::from_static(b"\0asm installed component");
        let digest = digest_of(&component);
        artifacts
            .store(&digest, component.clone())
            .await
            .expect("store artifact");

        let source = artifacts.source(&digest);
        let restored = source.read().await.expect("restore intact artifact");
        assert_eq!((*restored).as_ref(), component.as_ref());

        // 磁盘上的字节被改动后，来源拒绝返回，不会把不同代码交给运行时。
        let path = artifacts.path(&digest).expect("artifact path");
        fs::write(&path, b"\0asm tampered component").expect("tamper artifact");
        assert!(source.read().await.is_err());
    }
}
