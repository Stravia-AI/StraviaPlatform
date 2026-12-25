//! 面向内部大对象（如 EE 256 MiB JS 快照）的零 `sqlx` 流式对象存储 SPI（D5）。
//!
//! 刻意独立于现有 `artifact.rs`（避免改动热文件，同时不污染面向用户的
//! `stravia://artifacts/{id}` 与 `MAX_ARTIFACT_BYTES = 100 MiB` 约束）。
//! 后续 PR-2.3 在 `LocalArtifactStore` 中直接实现本 trait（通过 `object_store`
//! S3 Multipart 8 MiB 分片或本地原子 rename），实现流式内存峰值 `< 16 MiB`。

use crate::artifact::ArtifactError;

/// 流式原始对象读取器抽象。
pub type RawObjectReader = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// 原始大对象流式存储契约（不落 `artifacts` 元数据表、不受 100 MiB 用户产物上限限制）。
#[async_trait::async_trait]
pub trait ArtifactStreamStore: Send + Sync {
    /// 流式写入原始大对象至指定逻辑对象键（例如 `ee/js-snapshots/<id>`）。
    async fn put_stream(
        &self,
        key: &str,
        reader: RawObjectReader,
        expected_len: u64,
    ) -> Result<(), ArtifactError>;

    /// 流式打开指定逻辑对象键；对象不存在时返回 `Ok(None)`。
    async fn get_stream(&self, key: &str) -> Result<Option<RawObjectReader>, ArtifactError>;

    /// 幂等删除指定逻辑对象键（不存在时应返回 `Ok(())`）。
    async fn delete_object(&self, key: &str) -> Result<(), ArtifactError>;
}

/// 默认占位实现：尚未接入流式后端时显式返回 `ArtifactError::Storage` 错误。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedArtifactStreamStore;

#[async_trait::async_trait]
impl ArtifactStreamStore for UnsupportedArtifactStreamStore {
    async fn put_stream(
        &self,
        _key: &str,
        _reader: RawObjectReader,
        _expected_len: u64,
    ) -> Result<(), ArtifactError> {
        Err(ArtifactError::Storage("raw stream unsupported".to_owned()))
    }

    async fn get_stream(&self, _key: &str) -> Result<Option<RawObjectReader>, ArtifactError> {
        Err(ArtifactError::Storage("raw stream unsupported".to_owned()))
    }

    async fn delete_object(&self, _key: &str) -> Result<(), ArtifactError> {
        Err(ArtifactError::Storage("raw stream unsupported".to_owned()))
    }
}
