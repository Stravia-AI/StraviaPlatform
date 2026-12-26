//! 内部大对象与用户 Artifact 的 `objects/`、元数据及配额相互独立。
use super::*;
use futures::TryStreamExt;
use object_store::{MultipartUpload, ObjectStoreExt, path::Path};
use stravia_runtime_contract::artifact_stream::{ArtifactStreamStore, RawObjectReader};
use tokio_util::io::StreamReader;

const PART_BYTES: u64 = 8 * 1024 * 1024;

enum Target {
    Local(PathBuf),
    S3(Arc<s3_client::S3Client>, Path),
}

impl LocalArtifactStore {
    async fn raw_target(&self, key: &str) -> Result<Target, ArtifactError> {
        if key.len() > 1024 - "raw/".len()
            || key.split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return Err(ArtifactError::Invalid("invalid raw object key".into()));
        }
        let settings = self.transfer_settings(None).await?;
        // SPI 只有 key，没有对象归属元数据。首次使用绑定本实例及其克隆的命名空间；
        // 允许轮换凭据，切换存储位置则要求显式重建实例，不能把旧 key 发往新桶。
        let location = settings
            .s3
            .as_ref()
            .map(|s| (s.endpoint.clone(), s.bucket.clone()));
        if self.raw_location.get_or_init(|| location.clone()) != &location {
            return Err(ArtifactError::Storage(
                "Raw object storage location changed".into(),
            ));
        }
        match settings.s3 {
            Some(s3) => Ok(Target::S3(
                self.s3_client(&s3)?,
                Path::from(format!("raw/{key}")),
            )),
            // 单层摘要文件名也避免 Windows 保留名、大小写和中间路径符号链接问题。
            None => Ok(Target::Local(
                self.root
                    .join("raw")
                    .join(hex_bytes(&Sha256::digest(key.as_bytes()))),
            )),
        }
    }
}

fn length_error() -> ArtifactError {
    ArtifactError::Invalid("raw object length mismatch".into())
}

async fn upload_parts(
    upload: &mut dyn MultipartUpload,
    mut reader: RawObjectReader,
    mut remaining: u64,
) -> Result<(), ArtifactError> {
    // 串行提交，等 SDK 释放当前分片后再分配下一片。空对象由 SDK 在 complete 时补空片。
    while remaining != 0 {
        let len = remaining.min(PART_BYTES);
        let mut bytes = vec![0; len as usize];
        reader
            .read_exact(&mut bytes)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => length_error(),
                _ => storage_error(e),
            })?;
        upload
            .put_part(Bytes::from(bytes).into())
            .await
            .map_err(|_| ArtifactError::Storage("S3 upload part failed".into()))?;
        remaining -= len;
    }
    if reader.read(&mut [0]).await.map_err(storage_error)? != 0 {
        return Err(length_error());
    }
    upload
        .complete()
        .await
        .map_err(|_| ArtifactError::Storage("S3 complete multipart failed".into()))?;
    Ok(())
}

#[async_trait]
impl ArtifactStreamStore for LocalArtifactStore {
    async fn put_stream(
        &self,
        key: &str,
        reader: RawObjectReader,
        expected_len: u64,
    ) -> Result<(), ArtifactError> {
        if expected_len > 10_000 * PART_BYTES {
            return Err(ArtifactError::Invalid(
                "raw object exceeds multipart limit".into(),
            ));
        }
        match self.raw_target(key).await? {
            Target::Local(path) => {
                let dir = path.parent().expect("raw object directory");
                tokio::fs::create_dir_all(dir)
                    .await
                    .map_err(storage_error)?;
                let (file, temp) = tempfile::NamedTempFile::new_in(dir)
                    .map_err(storage_error)?
                    .into_parts();
                let mut file = tokio::fs::File::from_std(file);
                let n = tokio::io::copy(&mut reader.take(expected_len + 1), &mut file)
                    .await
                    .map_err(storage_error)?;
                if n != expected_len {
                    return Err(length_error());
                }
                file.flush().await.map_err(storage_error)?;
                drop(file);
                temp.persist(path).map_err(storage_error)
            }
            Target::S3(client, path) => {
                // 独立任务持有 upload，调用方在 CreateMultipartUpload 期间取消也要等到
                // 收到 upload ID 再清理。正常失败则先等待 Abort 完成，再把错误交还调用方。
                let (mut tx, rx) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let result = async {
                        let mut upload = client.store.put_multipart(&path).await.map_err(|_| ArtifactError::Storage("S3 create multipart failed".into()))?;
                        let result = tokio::select! {
                            biased;
                            _ = tx.closed() => Err(ArtifactError::Storage("S3 upload cancelled".into())),
                            result = upload_parts(upload.as_mut(), reader, expected_len) => result,
                        };
                        if result.is_err() && upload.abort().await.is_err() {
                            tracing::warn!("S3 multipart abort failed");
                        }
                        result
                    }.await;
                    // 调用方取消时接收端已关闭。
                    let _ = tx.send(result);
                });
                rx.await.map_err(storage_error)?
            }
        }
    }

    async fn get_stream(&self, key: &str) -> Result<Option<RawObjectReader>, ArtifactError> {
        match self.raw_target(key).await? {
            Target::Local(path) => match tokio::fs::File::open(path).await {
                Ok(file) => Ok(Some(Box::new(file))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(storage_error(e)),
            },
            Target::S3(client, path) => match client.store.get(&path).await {
                Ok(response) => {
                    let stream = response
                        .into_stream()
                        .map_err(|_| std::io::Error::other("S3 download stream failed"));
                    Ok(Some(Box::new(StreamReader::new(stream))))
                }
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(_) => Err(ArtifactError::Storage("S3 download failed".into())),
            },
        }
    }

    async fn delete_object(&self, key: &str) -> Result<(), ArtifactError> {
        match self.raw_target(key).await? {
            Target::Local(path) => match tokio::fs::remove_file(path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(storage_error(e)),
            },
            Target::S3(client, path) => match client.store.delete(&path).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
                Err(_) => Err(ArtifactError::Storage("S3 delete failed".into())),
            },
        }
    }
}
