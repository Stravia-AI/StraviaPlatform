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
        // 每次操作只取一次当前配置。跨位置的对象归属由持久化 key 的调用方校验。
        let settings = self.transfer_settings(None).await?;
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

// 不格式化 SDK 错误或响应体：其中可能带有请求 URL、签名和凭据。
fn s3_error(operation: &str, error: &object_store::Error) -> ArtifactError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(e) = source {
        if let Some(status) = e
            .downcast_ref::<object_store::RetryError>()
            .and_then(|e| e.status())
        {
            return ArtifactError::Storage(format!("S3 {operation} failed (HTTP {status})"));
        }
        if let Some(http) = e.downcast_ref::<object_store::client::HttpError>() {
            return ArtifactError::Storage(format!("S3 {operation} failed ({:?})", http.kind()));
        }
        source = e.source();
    }
    let category = match error {
        object_store::Error::PermissionDenied { .. } => "permission denied",
        object_store::Error::Unauthenticated { .. } => "unauthenticated",
        object_store::Error::NotFound { .. } => "not found",
        object_store::Error::Precondition { .. } => "precondition failed",
        _ => "storage or protocol error",
    };
    ArtifactError::Storage(format!("S3 {operation} failed ({category})"))
}

// 上游 reader 也可能封装带签名 URL 的网络请求，只保留 IO 类别。
fn stream_error(error: std::io::Error) -> ArtifactError {
    ArtifactError::Storage(format!("raw object stream failed ({:?})", error.kind()))
}

async fn put_local(
    path: PathBuf,
    reader: RawObjectReader,
    expected_len: u64,
    mut tx: tokio::sync::oneshot::Sender<()>,
) -> Result<(), ArtifactError> {
    let dir = path.parent().expect("raw object directory").to_owned();
    let (file, temp) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        tempfile::NamedTempFile::new_in(dir).map(|file| file.into_parts())
    })
    .await
    .map_err(storage_error)?
    .map_err(storage_error)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut input = reader.take(expected_len + 1);
    let copied = tokio::select! {
        biased;
        _ = tx.closed() => Err(ArtifactError::Storage("local upload cancelled".into())),
        result = tokio::io::copy(&mut input, &mut file) => match result {
            Ok(n) if n == expected_len => file.flush().await.map_err(storage_error),
            Ok(_) => Err(length_error()),
            Err(e) => Err(stream_error(e)),
        },
    };
    // into_std 等待仍在运行的阻塞写完成，显式关句柄后才允许删除或重命名。
    let file = file.into_std().await;
    tokio::task::spawn_blocking(move || {
        let synced = copied
            .and_then(|_| file.sync_all().map_err(storage_error))
            .and_then(|_| {
                if tx.is_closed() {
                    Err(ArtifactError::Storage("local upload cancelled".into()))
                } else {
                    Ok(())
                }
            });
        drop(file);
        if let Err(error) = synced {
            if let Err(e) = temp.close() {
                tracing::warn!(kind = ?e.kind(), "raw temporary file cleanup failed");
            }
            return Err(error);
        }
        temp.persist(&path).map_err(storage_error)?;
        #[cfg(unix)]
        std::fs::File::open(path.parent().expect("raw object directory"))
            .and_then(|dir| dir.sync_all())
            .map_err(storage_error)?;
        Ok(())
    })
    .await
    .map_err(storage_error)?
}

async fn put_s3(
    client: Arc<s3_client::S3Client>,
    path: Path,
    reader: RawObjectReader,
    expected_len: u64,
    mut tx: tokio::sync::oneshot::Sender<()>,
) -> Result<(), ArtifactError> {
    // 取消时仍等待 Create 返回 ID，但必须限制远端无响应时的后台任务寿命。
    let mut upload =
        tokio::time::timeout(Duration::from_secs(30), client.store.put_multipart(&path))
            .await
            .map_err(|_| ArtifactError::Storage("S3 create multipart timed out".into()))?
            .map_err(|e| s3_error("create multipart", &e))?;
    let result = tokio::select! {
        biased;
        _ = tx.closed() => Err(ArtifactError::Storage("S3 upload cancelled".into())),
        result = upload_parts(upload.as_mut(), reader, expected_len) => result,
    };
    if result.is_err() {
        match tokio::time::timeout(Duration::from_secs(10), upload.abort()).await {
            Ok(Ok(())) => (),
            Ok(Err(e)) => {
                tracing::warn!(reason = %s3_error("abort multipart", &e), "S3 multipart cleanup failed")
            }
            Err(_) => tracing::warn!("S3 multipart abort timed out"),
        }
    }
    result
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
                _ => stream_error(e),
            })?;
        upload
            .put_part(Bytes::from(bytes).into())
            .await
            .map_err(|e| s3_error("upload part", &e))?;
        remaining -= len;
    }
    if reader.read(&mut [0]).await.map_err(stream_error)? != 0 {
        return Err(length_error());
    }
    upload
        .complete()
        .await
        .map_err(|e| s3_error("complete multipart", &e))?;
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
        // 由独立任务持有临时资源，接收端关闭即取消，但清理不随调用方一起被 drop。
        let (tx, _cancel_on_drop) = tokio::sync::oneshot::channel();
        let task = match self.raw_target(key).await? {
            Target::Local(path) => tokio::spawn(put_local(path, reader, expected_len, tx)),
            Target::S3(client, path) => {
                tokio::spawn(put_s3(client, path, reader, expected_len, tx))
            }
        };
        task.await.map_err(storage_error)?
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
                        .map_err(|e| std::io::Error::other(s3_error("download stream", &e)));
                    Ok(Some(Box::new(StreamReader::new(stream))))
                }
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(e) => Err(s3_error("download", &e)),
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
                Err(e) => Err(s3_error("delete", &e)),
            },
        }
    }
}
