//! 显式附件按声明顺序从同一字节流收存。只替换调用者指定的空槽，不解释普通参数。
use super::{AuthorizedTools, ToolError, read};
use crate::agent::artifact::{MAX_PRINCIPAL_STAGING_BYTES, MAX_PRINCIPAL_STAGING_UPLOADS};
use bytes::Bytes;
use futures::{TryStreamExt, stream};
use serde::Deserialize;
use serde_json::Value;
use stravia_runtime_contract::artifact::{
    ArtifactByteStream, ArtifactError, ArtifactRef, MAX_ARTIFACT_BYTES,
};
use tokio::sync::oneshot;

/// 工具附件描述。`pointer` 是相对 arguments 的 JSON Pointer，必须指向显式 null；
/// `size` 是随后原始文件的精确字节数。只有读取主路径允许附加选择器。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFile {
    pointer: String,
    mime_type: String,
    size: u64,
    #[serde(default)]
    suffix: String,
}

impl ToolFile {
    fn validate(&self, name: &str, arguments: &Value) -> Result<(), ToolError> {
        if self.size > MAX_ARTIFACT_BYTES
            || !arguments.pointer(&self.pointer).is_some_and(Value::is_null)
        {
            return Err(invalid());
        }
        if name == read::TOOL_NAME
            && self.pointer != "/path"
            && !self
                .pointer
                .strip_prefix("/body/attachments/")
                .is_some_and(|index| index.parse::<usize>().is_ok())
        {
            return Err(invalid());
        }
        // 资产引用也是字符串；不能让错误的槽位把文件路径当作提示词或待合成的文本。
        if name == crate::media_generation::platform::TOOL_NAME
            && (arguments["type"] != "image"
                || !arguments["input"]["reference_images"].is_array()
                || !self
                    .pointer
                    .strip_prefix("/input/reference_images/")
                    .is_some_and(|index| index.parse::<usize>().is_ok()))
        {
            return Err(invalid());
        }
        if name.starts_with("agent_")
            && !self
                .pointer
                .strip_prefix("/artifacts/")
                .and_then(|path| path.strip_suffix("/path"))
                .is_some_and(|index| index.parse::<usize>().is_ok())
        {
            return Err(invalid());
        }
        if !self.suffix.is_empty()
            && (name != read::TOOL_NAME || self.pointer != "/path" || !self.suffix.starts_with(':'))
        {
            return Err(invalid());
        }
        // JSON 中的声明没有 HTTP Header 解析器保护。类型、子类型采用 RFC 6838 restricted-name。
        let mime = &self.mime_type;
        let essence = mime.split(';').next().unwrap_or_default().trim();
        let valid = |part: &str| {
            part.len() <= 127
                && part
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        };
        if !mime.is_ascii()
            || mime.bytes().any(|b| b.is_ascii_control())
            || !essence
                .split_once('/')
                .is_some_and(|(kind, sub)| valid(kind) && valid(sub))
            || essence.eq_ignore_ascii_case(read::text::SNAPSHOT_MIME)
            || crate::proxy::artifacts::upload_mime(mime).is_err()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn invalid() -> ToolError {
    ToolError::new("invalid_input", "Invalid tool attachment")
}

fn storage_error(error: impl std::fmt::Display) -> ToolError {
    tracing::warn!(%error, "tool attachment storage unavailable");
    ToolError::new("storage_unavailable", "Artifact storage is unavailable")
}

struct Input {
    source: ArtifactByteStream,
    pending: Bytes,
}

impl Input {
    async fn fill(&mut self) -> Result<bool, ArtifactError> {
        while self.pending.is_empty() {
            let Some(bytes) = self.source.try_next().await? else {
                return Ok(false);
            };
            self.pending = bytes;
        }
        Ok(true)
    }

    // ingest 持有 'static 流。每段读完才归还剩余字节，最后一段发布前须确认 EOF。
    fn segment(self, size: u64, last: bool) -> (ArtifactByteStream, oneshot::Receiver<Self>) {
        let (send, receive) = oneshot::channel();
        let bytes = stream::try_unfold(
            (self, size, send),
            move |(mut input, remaining, send)| async move {
                if remaining == 0 {
                    if last && input.fill().await? {
                        return Err(ArtifactError::Invalid(
                            "Unexpected bytes after files".into(),
                        ));
                    }
                    send.send(input)
                        .map_err(|_| ArtifactError::Invalid("Attachment cancelled".into()))?;
                    return Ok(None);
                }
                if !input.fill().await? {
                    return Err(ArtifactError::Invalid("Truncated tool attachment".into()));
                }
                let n = input.pending.len().min(remaining as usize);
                Ok(Some((
                    input.pending.split_to(n),
                    (input, remaining - n as u64, send),
                )))
            },
        );
        (Box::pin(bytes), receive)
    }
}

impl AuthorizedTools {
    pub(super) async fn attach_cli_files(
        &self,
        name: &str,
        mut arguments: Value,
        files: Vec<ToolFile>,
        source: ArtifactByteStream,
    ) -> Result<(Value, Vec<ArtifactRef>), ToolError> {
        if files.is_empty() || files.len() > MAX_PRINCIPAL_STAGING_UPLOADS as usize {
            return Err(invalid());
        }
        let mut total = 0;
        for (index, file) in files.iter().enumerate() {
            file.validate(name, &arguments)?;
            if files[..index]
                .iter()
                .any(|other| other.pointer == file.pointer)
            {
                return Err(invalid());
            }
            total += file.size;
        }
        if total > MAX_PRINCIPAL_STAGING_BYTES {
            return Err(invalid());
        }
        if !self
            .list()
            .await?
            .iter()
            .any(|tool| tool.exposed_name == name)
        {
            return Err(ToolError::new("tool_not_found", "Unknown tool"));
        }
        let owner = self.context.execution_principal();
        let store = self
            .gateway
            .artifact_store()
            .ok_or_else(|| storage_error("missing artifact store"))?;
        let retention = self
            .gateway
            .load_retention_window()
            .await
            .map_err(storage_error)?;
        let mut input = Input {
            source,
            pending: Bytes::new(),
        };
        let mut artifacts = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            let (bytes, rest) = input.segment(file.size, index + 1 == files.len());
            let artifact = store
                .ingest(
                    &owner,
                    file.mime_type.trim(),
                    Some(file.size),
                    bytes,
                    retention,
                )
                .await
                .map_err(|error| match error {
                    ArtifactError::Invalid(_) => invalid(),
                    ArtifactError::Unauthorized => {
                        ToolError::new("unauthorized", "CLI authorization expired")
                    }
                    ArtifactError::Forbidden => {
                        ToolError::new("authorization_failed", "CLI access denied")
                    }
                    other => storage_error(other),
                })?;
            input = rest.await.map_err(storage_error)?;
            let slot = arguments
                .pointer_mut(&file.pointer)
                .filter(|value| value.is_null())
                .ok_or_else(invalid)?;
            *slot = Value::String(artifact.reference() + &file.suffix);
            artifacts.push(artifact);
        }
        Ok((arguments, artifacts))
    }
}
