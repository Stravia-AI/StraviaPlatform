//! 显式本地附件与工具参数共用一次 POST，普通参数和返回的路径从不参与文件选择。
use crate::{Error, Result};
use futures::{StreamExt, stream};
use reqwest::{Body, RequestBuilder, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

const MAX_FILE: u64 = 100 * 1024 * 1024;
const MAX_METADATA: usize = 2 * 1024 * 1024;

/// 服务端按附件顺序返回的源文件引用，不是本地路径。
#[derive(Deserialize, Serialize)]
pub(super) struct Artifact {
    pub(super) path: String,
    mime_type: String,
    size: u64,
}

/// 快捷命令和通用调用显式选择的本地文件，指向 arguments 中的空槽。
#[derive(Clone)]
pub(crate) struct Input {
    pub(super) pointer: String,
    pub(super) path: PathBuf,
    pub(super) suffix: String,
}

/// JSON 对象只能来自 --args 字面量或唯一的 stdin；不解释其中的路径字符串。
pub(super) fn arguments(mut args: String, files: &[Input]) -> Result<Value> {
    if args == "-" {
        if files.iter().any(|input| input.path == Path::new("-")) {
            return Err(Error::Usage("Cannot use stdin for both --args and --file."));
        }
        args.clear();
        io::stdin()
            .lock()
            .take(MAX_METADATA as u64 + 1)
            .read_to_string(&mut args)
            .map_err(|_| Error::Failed("Cannot read UTF-8 JSON from stdin."))?;
    }
    if args.len() > MAX_METADATA {
        return Err(Error::Usage("Tool arguments exceed 2 MiB."));
    }
    serde_json::from_str::<Value>(&args)
        .ok()
        .filter(Value::is_object)
        .ok_or(Error::Usage("--args must be a JSON object."))
}

impl std::str::FromStr for Input {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (pointer, path) = value
            .split_once('=')
            .filter(|(pointer, path)| pointer.starts_with('/') && !path.is_empty())
            .ok_or("Expected /pointer=path for --file.")?;
        Ok(Self {
            pointer: pointer.into(),
            path: path.into(),
            suffix: String::new(),
        })
    }
}

// 只声明文件类型。内容校验、模态约束和可用能力仍由实例执行。
fn mime_type(path: &Path) -> Result<&'static str> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    Ok(match ext.to_ascii_lowercase().as_str() {
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "aac" | "adts" => "audio/aac",
        "aif" | "aiff" => "audio/aiff",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        _ => {
            return Err(Error::Usage(
                "Unsupported input file type. Use a text, Office, image or audio extension.",
            ));
        }
    })
}

#[derive(Serialize)]
struct Part {
    pointer: String,
    suffix: String,
    mime_type: &'static str,
    size: u64,
    #[serde(skip)]
    file: File,
}

impl Input {
    fn open(self) -> Result<Part> {
        let (file, size, mime_type) = if self.path == Path::new("-") {
            // 帧头先于文件字节，因此只对长度未知的 stdin 使用匿名临时文件。
            let mut file =
                tempfile::tempfile().map_err(|_| Error::Failed("Cannot stage stdin."))?;
            let size = io::copy(&mut io::stdin().lock().take(MAX_FILE + 1), &mut file)
                .map_err(|_| Error::Failed("Cannot read or stage stdin."))?;
            file.rewind()
                .map_err(|_| Error::Failed("Cannot rewind staged stdin."))?;
            (file, size, "text/plain")
        } else {
            let mime_type = mime_type(&self.path)?;
            let (file, size) = crate::open_regular_file(&self.path).map_err(|err| {
                Error::ToolFailed(format!(
                    "Cannot open regular input file {:?}: {err}",
                    self.path
                ))
            })?;
            (file, size, mime_type)
        };
        if size > MAX_FILE {
            return Err(Error::Usage("Input file exceeds 100 MiB."));
        }
        Ok(Part {
            pointer: self.pointer,
            suffix: self.suffix,
            mime_type,
            size,
            file,
        })
    }
}

/// 只从 files 读取本地数据，arguments 中的字符串始终按字面量传递。
pub(crate) struct Call {
    pub(super) arguments: Value,
    pub(crate) files: Vec<Input>,
}

impl Call {
    /// 保留无附件 JSON 契约；有附件时预检后按声明顺序流式发送，读错中止请求。
    pub(crate) fn apply(self, request: RequestBuilder) -> Result<RequestBuilder> {
        #[derive(Serialize)]
        struct Envelope {
            arguments: Value,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            files: Vec<Part>,
        }
        if self.files.len() > 16 {
            return Err(Error::Usage("Attach at most 16 files."));
        }
        let mut stdin = false;
        for (index, input) in self.files.iter().enumerate() {
            if !self
                .arguments
                .pointer(&input.pointer)
                .is_some_and(Value::is_null)
            {
                return Err(Error::Usage(
                    "Each --file pointer must select a null argument.",
                ));
            }
            if self.files[..index]
                .iter()
                .any(|other| other.pointer == input.pointer)
            {
                return Err(Error::Usage("Duplicate --file pointer."));
            }
            if input.path == Path::new("-") {
                if stdin {
                    return Err(Error::Usage("Only one attachment may use stdin."));
                }
                stdin = true;
            }
        }
        let envelope = Envelope {
            arguments: self.arguments,
            files: self
                .files
                .into_iter()
                .map(Input::open)
                .collect::<Result<_>>()?,
        };
        if envelope.files.is_empty() {
            return Ok(request.json(&envelope));
        }
        let mut header = vec![0; 4];
        serde_json::to_writer(&mut header, &envelope)
            .map_err(|_| Error::Failed("Cannot encode tool arguments."))?;
        let length = header.len() - 4;
        if length > MAX_METADATA {
            return Err(Error::Usage("Attachment metadata exceeds 2 MiB."));
        }
        header[..4].copy_from_slice(&(length as u32).to_be_bytes());
        let bytes = envelope.files.iter().map(|part| part.size).sum::<u64>();
        if bytes > 400 * 1024 * 1024 {
            return Err(Error::Usage("Attachments exceed 400 MiB in total."));
        }
        let total = header.len() as u64 + bytes;
        let files = stream::iter(envelope.files).flat_map(|mut part| {
            stream::iter(std::iter::from_fn(move || {
                if part.size == 0 {
                    return None;
                }
                // 按需读取，单块最多 1 MiB，避免大附件把底层文件读取延迟放大数千次。
                let mut bytes = vec![0; part.size.min(1024 * 1024) as usize];
                part.size -= bytes.len() as u64;
                Some(part.file.read_exact(&mut bytes).map(|()| bytes))
            }))
        });
        let body = stream::once(async move { Ok(header) }).chain(files);
        Ok(request
            .header(header::CONTENT_TYPE, "application/vnd.stravia.tool-files")
            .header(header::CONTENT_LENGTH, total)
            .body(Body::wrap_stream(body)))
    }
}

/// 已验证的临时下载授权。只认工具返回的 HTTP(S) 取件地址，不接受内嵌认证信息。
pub(super) struct Grant<'a> {
    path: &'a str,
    url: url::Url,
    size: u64,
}

/// 只公开保存结果和可复用引用，不包含签名或服务端文件名。
#[derive(Serialize)]
pub(super) struct Saved<'a> {
    project_id: &'a str,
    path: &'a str,
    pub(super) size: u64,
    pub(super) output: std::borrow::Cow<'a, str>,
}

impl<'a> Grant<'a> {
    /// 交付链接或保存文件均要求完整、未过期的授权；本地校验不能替代取件端鉴权。
    pub(super) fn parse(data: &'a Value) -> Result<Self> {
        const INVALID: Error = Error::Failed("Missing, invalid or expired download authorization.");
        #[derive(Deserialize)]
        struct Download<'a> {
            path: &'a str,
            download_url: &'a str,
            size: u64,
            expires_at: u64,
        }
        let grant = Download::deserialize(data).map_err(|_| INVALID)?;
        let url = url::Url::parse(grant.download_url).map_err(|_| INVALID)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| INVALID)?;
        if grant.size > MAX_FILE
            || u128::from(grant.expires_at) <= now.as_millis()
            || !grant.path.starts_with("stravia://artifacts/")
            || !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(INVALID);
        }
        Ok(Self {
            path: grant.path,
            url,
            size: grant.size,
        })
    }

    /// 仅对明确指定的本地目标消费授权。按字节核对完整性，失败不发布残缺文件，不覆盖已有文件。
    pub(super) async fn save(
        self,
        api: &crate::api::Api,
        project_id: &'a str,
        path: &'a Path,
    ) -> Result<Saved<'a>> {
        const INCOMPLETE: Error = Error::Failed("Incomplete download or unexpected file size.");
        const WRITE: Error =
            Error::Failed("Cannot save output. Choose a new file in a writable directory.");
        if path.try_exists().map_err(|_| WRITE)? {
            return Err(WRITE);
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().ok_or(WRITE)?).map_err(|_| WRITE)?;
        let mut response = api.download(self.url).await?;
        let mut remaining = self.size;
        while let Some(chunk) = response.chunk().await.map_err(|_| INCOMPLETE)? {
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .ok_or(INCOMPLETE)?;
            temp.write_all(&chunk).map_err(|_| WRITE)?;
        }
        if remaining != 0 {
            return Err(INCOMPLETE);
        }
        temp.as_file().sync_all().map_err(|_| WRITE)?;
        temp.persist_noclobber(path).map_err(|_| WRITE)?;
        Ok(Saved {
            project_id,
            path: self.path,
            size: self.size,
            output: path.to_string_lossy(),
        })
    }
}
