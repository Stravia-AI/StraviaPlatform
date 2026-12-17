//! Structured attachment admission and per-attempt transfer representations.
use base64::Engine;
use bytes::Bytes;
use serde::Deserialize;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use stravia_protocol_codec::attachment::{
    AttachmentDelivery, AttachmentKind, attachment_delivery, inline_media_type_supported,
    url_media_type_supported,
};
use stravia_runtime_contract::artifact::{
    ArtifactError, ArtifactId, ArtifactSettings, ArtifactStore,
};
use stravia_runtime_contract::hook::ReadExposureScope;
use stravia_runtime_contract::protocol::ids::ProtocolId;
use stravia_runtime_contract::protocol::ir::{
    AiRequest, ContentBlock, DocumentSource, MediaSource, MessageContent, ToolResultContentKind,
};
use stravia_runtime_contract::{CancellationToken, Principal};

pub(crate) use stravia_media::ingest::{
    PublicReadResource, fetch_public_file_with_proxy, fetch_public_read_resource_with_proxy,
};

pub(crate) async fn settings(gateway: &crate::Gateway) -> Result<ArtifactSettings, ArtifactError> {
    gateway.load_artifact_settings().await
}

pub(crate) async fn retention(gateway: &crate::Gateway) -> Result<Duration, ArtifactError> {
    gateway
        .load_retention_window()
        .await
        .map_err(|e| ArtifactError::Storage(e.to_string()))
}

pub(crate) async fn normalize_request(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut AiRequest,
    cancellation: &CancellationToken,
) -> Result<(), ArtifactError> {
    scrub_request(request)?;
    append_upload_instructions(gateway, request).await?;
    let retention = retention(gateway).await?;
    normalize_request_blocks(gateway, principal, request, cancellation, retention).await
}

/// Shared requests stay borrowed until scrubbing, instructions, or attachments
/// require mutation. SQL settings and attachment validation still run per call.
pub(crate) async fn normalize_shared_request(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut Arc<AiRequest>,
    cancellation: &CancellationToken,
) -> Result<(), ArtifactError> {
    if request_contains_upload_grant(request)? {
        scrub_request(Arc::make_mut(request))?;
    }
    if let Some(instructions) = crate::agent::upload_grant::upload_instructions(gateway).await?
        && needs_upload_instructions(request, &instructions)
    {
        append_instructions(Arc::make_mut(request), &instructions);
    }
    let retention = retention(gateway).await?;
    if request
        .items
        .iter()
        .any(|item| matches!(&item.content, MessageContent::Blocks(blocks) if has_media(blocks)))
    {
        normalize_request_blocks(
            gateway,
            principal,
            Arc::make_mut(request),
            cancellation,
            retention,
        )
        .await?;
    }
    Ok(())
}

fn scrub_request(request: &mut AiRequest) -> Result<(), ArtifactError> {
    fn scrub(text: &mut String) {
        if let std::borrow::Cow::Owned(clean) =
            crate::agent::upload_grant::scrub_upload_grants(text)
        {
            *text = clean;
        }
    }
    scrub(&mut request.model);
    if let Some(text) = &mut request.instructions {
        scrub(text);
    }
    scrub_serialized(&mut request.generation)?;
    scrub_serialized(&mut request.stream)?;
    scrub_serialized(&mut request.tools)?;
    scrub_serialized(&mut request.tool_choice)?;
    scrub_serialized(&mut request.reasoning)?;
    scrub_serialized(&mut request.response_format)?;
    scrub_serialized(&mut request.parameters)?;
    scrub_serialized(&mut request.meta.vendor)?;
    if let Some(raw) = &mut request.meta.raw {
        if let Some(body) = &mut raw.body {
            crate::agent::upload_grant::scrub_upload_grant_value(body);
        }
        scrub_serialized(&mut raw.headers)?;
        scrub(&mut raw.method);
        scrub(&mut raw.path);
    }
    for item in &mut request.items {
        match &mut item.content {
            MessageContent::Text(text) if text_contains_upload_grant(text) => {
                scrub(Arc::make_mut(text));
            }
            MessageContent::Text(_) => {}
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    if block_contains_upload_grant(block)? {
                        let mut value = serde_json::to_value(&*block)
                            .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                        crate::agent::upload_grant::scrub_upload_grant_value(&mut value);
                        *block = serde_json::from_value(value)
                            .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                    }
                }
            }
        }
        if let Some(calls) = &mut item.tool_calls {
            for call in calls {
                let mut id = std::mem::take(&mut call.id).into_string();
                scrub(&mut id);
                call.id = id.into();
                scrub(&mut call.name);
                scrub(&mut call.arguments);
            }
        }
        if let Some(id) = &mut item.tool_call_id {
            let mut value = std::mem::take(id).into_string();
            scrub(&mut value);
            *id = value.into();
        }
        if let Some(meta) = &mut item.meta {
            scrub_serialized(meta)?;
        }
    }
    Ok(())
}

fn needs_upload_instructions(request: &AiRequest, instructions: &str) -> bool {
    request
        .instructions
        .as_ref()
        .is_none_or(|current| !current.contains(instructions))
}

fn append_instructions(request: &mut AiRequest, instructions: &str) {
    let current = request.instructions.get_or_insert_default();
    if !current.is_empty() {
        current.push_str("\n\n");
    }
    current.push_str(instructions);
}

async fn append_upload_instructions(
    gateway: &crate::Gateway,
    request: &mut AiRequest,
) -> Result<(), ArtifactError> {
    if let Some(instructions) = crate::agent::upload_grant::upload_instructions(gateway).await?
        && needs_upload_instructions(request, &instructions)
    {
        append_instructions(request, &instructions);
    }
    Ok(())
}

async fn normalize_request_blocks(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut AiRequest,
    cancellation: &CancellationToken,
    retention: Duration,
) -> Result<(), ArtifactError> {
    for item in &mut request.items {
        if let MessageContent::Blocks(blocks) = &mut item.content {
            normalize_blocks(gateway, principal, blocks, cancellation, retention).await?;
        }
    }
    Ok(())
}

fn text_contains_upload_grant(text: &str) -> bool {
    text.contains("stravia_upload_")
}

fn block_contains_upload_grant(block: &ContentBlock) -> Result<bool, ArtifactError> {
    match block {
        ContentBlock::Text { text, .. } => Ok(text_contains_upload_grant(text)),
        ContentBlock::Thinking {
            thinking,
            signature,
        } => Ok(text_contains_upload_grant(thinking)
            || signature.as_deref().is_some_and(text_contains_upload_grant)),
        ContentBlock::Reasoning {
            summary,
            content,
            encrypted_content,
        } => Ok(summary
            .iter()
            .chain(content)
            .any(|text| text_contains_upload_grant(text))
            || encrypted_content
                .as_deref()
                .is_some_and(text_contains_upload_grant)),
        _ => contains_upload_grant(block),
    }
}

fn request_contains_upload_grant(request: &AiRequest) -> Result<bool, ArtifactError> {
    if text_contains_upload_grant(&request.model)
        || request
            .instructions
            .as_deref()
            .is_some_and(text_contains_upload_grant)
        || contains_upload_grant(&request.generation)?
        || contains_upload_grant(&request.stream)?
        || contains_upload_grant(&request.tools)?
        || contains_upload_grant(&request.tool_choice)?
        || contains_upload_grant(&request.reasoning)?
        || contains_upload_grant(&request.response_format)?
        || contains_upload_grant(&request.parameters)?
        || contains_upload_grant(&request.meta.vendor)?
    {
        return Ok(true);
    }
    if let Some(raw) = &request.meta.raw
        && (text_contains_upload_grant(&raw.method)
            || text_contains_upload_grant(&raw.path)
            || contains_upload_grant(&raw.headers)?
            || contains_upload_grant(&raw.body)?)
    {
        return Ok(true);
    }
    for item in &request.items {
        match &item.content {
            MessageContent::Text(text) if text_contains_upload_grant(text) => return Ok(true),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    if block_contains_upload_grant(block)? {
                        return Ok(true);
                    }
                }
            }
            _ => {}
        }
        if let Some(calls) = &item.tool_calls {
            for call in calls {
                if text_contains_upload_grant(call.id.as_str())
                    || text_contains_upload_grant(&call.name)
                    || text_contains_upload_grant(&call.arguments)
                {
                    return Ok(true);
                }
            }
        }
        if item
            .tool_call_id
            .as_ref()
            .is_some_and(|id| text_contains_upload_grant(id.as_str()))
            || contains_upload_grant(&item.meta)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn normalize_response(
    gateway: &crate::Gateway,
    principal: &Principal,
    response: &mut stravia_runtime_contract::protocol::ir::AiResponse,
    cancellation: &CancellationToken,
) -> Result<(), ArtifactError> {
    let retention = retention(gateway).await?;
    for item in &mut response.items {
        normalize_item(gateway, principal, item, cancellation, retention).await?;
    }
    Ok(())
}

pub(crate) async fn normalize_stream_delta(
    gateway: &crate::Gateway,
    principal: &Principal,
    delta: &mut stravia_runtime_contract::protocol::ir::AiStreamDelta,
    cancellation: &CancellationToken,
) -> Result<(), ArtifactError> {
    let stravia_runtime_contract::protocol::ir::AiStreamDelta::ItemDone { item, .. } = delta else {
        return Ok(());
    };
    let MessageContent::Blocks(blocks) = &mut item.content else {
        return Ok(());
    };
    if !has_media(blocks) {
        return Ok(());
    }
    normalize_blocks(
        gateway,
        principal,
        blocks,
        cancellation,
        retention(gateway).await?,
    )
    .await
}

async fn normalize_item(
    gateway: &crate::Gateway,
    principal: &Principal,
    item: &mut stravia_runtime_contract::protocol::ir::AiItem,
    cancellation: &CancellationToken,
    retention: Duration,
) -> Result<(), ArtifactError> {
    if let MessageContent::Blocks(blocks) = &mut item.content {
        normalize_blocks(gateway, principal, blocks, cancellation, retention).await?;
    }
    Ok(())
}

fn scrub_serialized<T: serde::Serialize + serde::de::DeserializeOwned>(
    field: &mut T,
) -> Result<(), ArtifactError> {
    if contains_upload_grant(field)? {
        let mut value =
            serde_json::to_value(&*field).map_err(|e| ArtifactError::Invalid(e.to_string()))?;
        crate::agent::upload_grant::scrub_upload_grant_value(&mut value);
        *field =
            serde_json::from_value(value).map_err(|e| ArtifactError::Invalid(e.to_string()))?;
    }
    Ok(())
}

fn contains_upload_grant(value: &impl serde::Serialize) -> Result<bool, ArtifactError> {
    struct Scan {
        matched: usize,
        found: bool,
    }
    impl std::io::Write for Scan {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            const PREFIX: &[u8] = b"stravia_upload_";
            for &byte in bytes {
                if self.found {
                    break;
                }
                if byte == PREFIX[self.matched] {
                    self.matched += 1;
                } else {
                    self.matched = usize::from(byte == PREFIX[0]);
                }
                if self.matched == PREFIX.len() {
                    self.found = true;
                }
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut scan = Scan {
        matched: 0,
        found: false,
    };
    serde_json::to_writer(&mut scan, value).map_err(|e| ArtifactError::Invalid(e.to_string()))?;
    Ok(scan.found)
}

fn normalize_blocks<'a>(
    gateway: &'a crate::Gateway,
    principal: &'a Principal,
    blocks: &'a mut [ContentBlock],
    cancellation: &'a CancellationToken,
    retention: Duration,
) -> futures::future::BoxFuture<'a, Result<(), ArtifactError>> {
    Box::pin(async move {
        for block in blocks {
            match block {
                ContentBlock::Image { source, .. } | ContentBlock::Audio { source } => {
                    normalize_source(gateway, principal, source, cancellation, retention).await?
                }
                ContentBlock::File { source, media_type }
                | ContentBlock::Video { source, media_type } => {
                    normalize_source(gateway, principal, source, cancellation, retention).await?;
                    if let Some(reference) = artifact_reference(source) {
                        let reader = store(gateway)?
                            .open(principal, &ArtifactId::from_reference(reference)?)
                            .await?;
                        *media_type = Some(reader.artifact.mime_type.clone());
                    }
                }
                ContentBlock::Document { source, .. } => match source {
                    DocumentSource::Base64Pdf { data } => {
                        let mut media = MediaSource::Base64 {
                            media_type: "application/pdf".into(),
                            data: std::mem::take(data),
                        };
                        normalize_source(gateway, principal, &mut media, cancellation, retention)
                            .await?;
                        let MediaSource::Url(reference) = media else {
                            unreachable!()
                        };
                        *source = DocumentSource::Url(reference);
                    }
                    DocumentSource::Url(url) => {
                        let mut media = MediaSource::Url(std::mem::take(url));
                        normalize_source(gateway, principal, &mut media, cancellation, retention)
                            .await?;
                        let MediaSource::Url(reference) = media else {
                            unreachable!()
                        };
                        *url = reference;
                    }
                    DocumentSource::Blocks { content } => {
                        normalize_blocks(gateway, principal, content, cancellation, retention)
                            .await?
                    }
                    DocumentSource::PlainText { .. } => {}
                },
                ContentBlock::SearchResult { content, .. } => {
                    normalize_blocks(gateway, principal, content, cancellation, retention).await?
                }
                ContentBlock::ToolResult {
                    content,
                    content_kind: Some(ToolResultContentKind::ContentBlocks),
                    ..
                }
                | ContentBlock::ServerToolResult {
                    content,
                    content_kind: Some(ToolResultContentKind::ContentBlocks),
                    ..
                } => {
                    let mut nested = Vec::<ContentBlock>::deserialize(&*content)
                        .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                    normalize_blocks(gateway, principal, &mut nested, cancellation, retention)
                        .await?;
                    *content = serde_json::to_value(nested)
                        .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                }
                _ => {}
            }
        }
        Ok(())
    })
}

fn has_media(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| match block {
        ContentBlock::Image { .. }
        | ContentBlock::Audio { .. }
        | ContentBlock::File { .. }
        | ContentBlock::Video { .. } => true,
        ContentBlock::Document { source, .. } => match source {
            DocumentSource::PlainText { .. } => false,
            DocumentSource::Blocks { content } => has_media(content),
            _ => true,
        },
        ContentBlock::SearchResult { content, .. } => has_media(content),
        ContentBlock::ToolResult {
            content_kind: Some(ToolResultContentKind::ContentBlocks),
            ..
        }
        | ContentBlock::ServerToolResult {
            content_kind: Some(ToolResultContentKind::ContentBlocks),
            ..
        } => true,
        _ => false,
    })
}

fn store(gateway: &crate::Gateway) -> Result<&dyn ArtifactStore, ArtifactError> {
    gateway
        .artifact_store
        .as_deref()
        .ok_or_else(|| ArtifactError::Storage("Artifact storage is unavailable".into()))
}

/// Artifact Reference 的 scheme；以它开头但不是精确 Artifact Reference 的值一律无效。
const ARTIFACT_SCHEME: &str = "stravia://";

/// 来源中的 Artifact Reference：`Url` 与 Artifact 形式的 `FileId` 走同一条交付路径。
fn artifact_reference(source: &MediaSource) -> Option<&str> {
    match source {
        MediaSource::Url(reference) => Some(reference),
        MediaSource::FileId { file_id, .. } if file_id.starts_with(ARTIFACT_SCHEME) => {
            Some(file_id)
        }
        _ => None,
    }
}

/// 校验引用格式（带查询串、fragment 或任何后缀都无效），并延长其保留期。
async fn extend_artifact_reference(
    gateway: &crate::Gateway,
    principal: &Principal,
    reference: &str,
    retention: Duration,
) -> Result<(), ArtifactError> {
    let id = ArtifactId::from_reference(reference)?;
    store(gateway)?
        .extend_retention(principal, &id, retention)
        .await
}

async fn normalize_source(
    gateway: &crate::Gateway,
    principal: &Principal,
    source: &mut MediaSource,
    cancellation: &CancellationToken,
    retention: Duration,
) -> Result<(), ArtifactError> {
    let (mime, bytes) = match source {
        MediaSource::Url(url) => {
            if url.starts_with(ARTIFACT_SCHEME) {
                extend_artifact_reference(gateway, principal, url, retention).await?;
                return Ok(());
            }
            if url.starts_with("sa:") || url.starts_with("https://stravia/artifact/") {
                return Err(ArtifactError::Invalid("Invalid Artifact Reference".into()));
            }
            let resolver = gateway
                .web_access()
                .resolve_fetch_proxy()
                .await
                .map_err(ArtifactError::Invalid)?;
            fetch_public_file_with_proxy(url, cancellation, resolver.as_ref())
                .await
                .map_err(|e| ArtifactError::Invalid(e.message))?
        }
        MediaSource::Base64 { media_type, data } => {
            const MAX: usize = 100 * 1024 * 1024;
            if data.len() > MAX.div_ceil(3) * 4 {
                return Err(ArtifactError::Invalid("Attachment exceeds 100 MiB".into()));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| ArtifactError::Invalid("Invalid attachment base64".into()))?;
            if bytes.len() > MAX {
                return Err(ArtifactError::Invalid("Attachment exceeds 100 MiB".into()));
            }
            (media_type.clone(), Bytes::from(bytes))
        }
        // Artifact 的 FileId 与 Url 共用同一套准入与交付，来源保持引用形式，到 Target
        // 交付时才改写；供应商自己的 file id 原样透传。
        MediaSource::FileId { file_id, .. } => {
            if file_id.starts_with(ARTIFACT_SCHEME) {
                extend_artifact_reference(gateway, principal, file_id, retention).await?;
            }
            return Ok(());
        }
    };
    let size = bytes.len() as u64;
    let artifact = store(gateway)?
        .ingest(
            principal,
            &mime,
            Some(size),
            Box::pin(futures::stream::once(async move { Ok(bytes) })),
            retention,
        )
        .await?;
    *source = MediaSource::Url(artifact.reference());
    Ok(())
}

/// Called anew for each selected Target, never as a response to upstream URL failure.
#[cfg(test)]
pub(crate) async fn materialize_request(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut Arc<AiRequest>,
    protocol: Option<ProtocolId>,
) -> Result<Vec<(String, ArtifactId)>, ArtifactError> {
    let (transfers, _) = materialize_request_inner(
        gateway,
        principal,
        request,
        protocol,
        false,
        &CancellationToken::new(),
        ReadExposureScope::FULL,
    )
    .await?;
    Ok(transfers)
}

/// Materializes media attachments for a vendor execution attempt, applying
/// configured deterministic image compression and per-operation deferred inline
/// media handles when supported by the target protocol. Only add stable
/// reference hints for modalities allowed by this run's effective read scope;
/// native delivery is independent of that scope.
pub(crate) async fn materialize_request_for_vendor(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut Arc<AiRequest>,
    protocol: Option<ProtocolId>,
    vendor_protocol: &str,
    cancellation: &CancellationToken,
    read_scope: ReadExposureScope,
) -> Result<Option<Arc<super::inline_registry::InlineMediaRegistry>>, ArtifactError> {
    let defer_inline =
        super::inline_registry::supports_deferred_inline_media(protocol, vendor_protocol);
    let (_, inline_media) = materialize_request_inner(
        gateway,
        principal,
        request,
        protocol,
        defer_inline,
        cancellation,
        read_scope,
    )
    .await?;
    Ok(inline_media)
}

async fn materialize_request_inner(
    gateway: &crate::Gateway,
    principal: &Principal,
    request: &mut Arc<AiRequest>,
    protocol: Option<ProtocolId>,
    defer_inline: bool,
    cancellation: &CancellationToken,
    read_scope: ReadExposureScope,
) -> Result<
    (
        Vec<(String, ArtifactId)>,
        Option<Arc<super::inline_registry::InlineMediaRegistry>>,
    ),
    ArtifactError,
> {
    if !request
        .items
        .iter()
        .any(|item| matches!(&item.content, MessageContent::Blocks(blocks) if has_media(blocks)))
    {
        return Ok((Vec::new(), None));
    }
    let settings = settings(gateway).await?;
    let retention = retention(gateway).await?;
    let target = protocol.map(|protocol| protocol.protocol);
    let delivers_images_via_external_url = settings.external_signed_downloads
        && target.is_some_and(|target| attachment_delivery(target, AttachmentKind::Image).url);
    let image_overrides = if !delivers_images_via_external_url {
        super::image_compression::plan_image_compression(
            gateway,
            principal,
            &request.items,
            &settings.image_compression,
            retention,
            cancellation,
        )
        .await
    } else {
        std::collections::HashMap::new()
    };

    let store_arc: Arc<dyn ArtifactStore> = gateway
        .artifact_store
        .as_ref()
        .cloned()
        .ok_or_else(|| ArtifactError::Storage("Artifact storage is unavailable".into()))?;
    let access = ArtifactAccess {
        store: store_arc.as_ref(),
        store_arc: Arc::clone(&store_arc),
        principal,
        settings: &settings,
        retention,
        read_scope,
        image_overrides: &image_overrides,
    };
    let mut transfers = Vec::new();
    let mut registry = defer_inline.then(super::inline_registry::InlineMediaRegistry::new);
    let mut image_slot_cursor = 0usize;
    for item in &mut Arc::make_mut(request).items {
        if let MessageContent::Blocks(blocks) = &mut item.content {
            materialize_blocks(
                &access,
                blocks,
                protocol,
                &mut transfers,
                registry.as_mut(),
                &mut image_slot_cursor,
            )
            .await?;
        }
    }
    let inline_media = registry.filter(|reg| !reg.is_empty()).map(Arc::new);
    Ok((transfers, inline_media))
}

struct ArtifactAccess<'a> {
    store: &'a dyn ArtifactStore,
    store_arc: Arc<dyn ArtifactStore>,
    principal: &'a Principal,
    settings: &'a ArtifactSettings,
    retention: Duration,
    read_scope: ReadExposureScope,
    image_overrides: &'a std::collections::HashMap<usize, ArtifactId>,
}

fn materialize_blocks<'a>(
    access: &'a ArtifactAccess<'a>,
    blocks: &'a mut Vec<ContentBlock>,
    protocol: Option<ProtocolId>,
    transfers: &'a mut Vec<(String, ArtifactId)>,
    mut inline_registry: Option<&'a mut super::inline_registry::InlineMediaRegistry>,
    image_slot_cursor: &'a mut usize,
) -> futures::future::BoxFuture<'a, Result<(), ArtifactError>> {
    Box::pin(async move {
        let mut references = String::new();
        let mut attachment_index = 0;
        for block in blocks.iter_mut() {
            // Artifact 形式的 FileId 在改写为 Url/Base64 后会丢失 detail，先并入 Image 自身字段。
            if let ContentBlock::Image {
                source:
                    MediaSource::FileId {
                        file_id,
                        detail: file_detail,
                    },
                detail,
                ..
            } = block
                && file_id.starts_with(ARTIFACT_SCHEME)
                && detail.is_none()
            {
                *detail = file_detail.take();
            }
            let kind = AttachmentKind::of_block(block);
            match block {
                ContentBlock::Image { source, .. }
                | ContentBlock::Audio { source }
                | ContentBlock::File { source, .. }
                | ContentBlock::Video { source, .. } => {
                    let Some(kind) = kind else { continue };
                    let override_id = if matches!(kind, AttachmentKind::Image)
                        && artifact_reference(source).is_some()
                    {
                        let slot_index = *image_slot_cursor;
                        *image_slot_cursor += 1;
                        access.image_overrides.get(&slot_index)
                    } else {
                        None
                    };
                    attachment_index += 1;
                    let hint = materialize_source(
                        access,
                        source,
                        protocol,
                        kind,
                        transfers,
                        inline_registry.as_deref_mut(),
                        override_id,
                    )
                    .await?;
                    if let Some(reference) = hint.as_ref().and_then(artifact_reference) {
                        let _ = writeln!(
                            references,
                            "Attachment {attachment_index} ({kind}): {reference}",
                            kind = kind.as_str()
                        );
                    }
                }
                ContentBlock::Document { source, .. } => match source {
                    DocumentSource::Url(url) => {
                        attachment_index += 1;
                        let mut media = MediaSource::Url(url.clone());
                        let hint = materialize_source(
                            access,
                            &mut media,
                            protocol,
                            AttachmentKind::Document,
                            transfers,
                            inline_registry.as_deref_mut(),
                            None,
                        )
                        .await?;
                        if hint.is_some() {
                            let _ = writeln!(
                                references,
                                "Attachment {attachment_index} (document): {url}"
                            );
                        }
                        *source = match media {
                            MediaSource::Url(url) => DocumentSource::Url(url),
                            MediaSource::Base64 { data, media_type }
                                if media_type == "application/pdf" =>
                            {
                                DocumentSource::Base64Pdf { data }
                            }
                            _ => {
                                return Err(ArtifactError::Invalid(
                                    "Document inline representation requires PDF".into(),
                                ));
                            }
                        };
                    }
                    DocumentSource::Blocks { content } => {
                        materialize_blocks(
                            access,
                            content,
                            protocol,
                            transfers,
                            inline_registry.as_deref_mut(),
                            image_slot_cursor,
                        )
                        .await?
                    }
                    _ => {}
                },
                ContentBlock::SearchResult { content, .. } => {
                    materialize_blocks(
                        access,
                        content,
                        protocol,
                        transfers,
                        inline_registry.as_deref_mut(),
                        image_slot_cursor,
                    )
                    .await?
                }
                ContentBlock::ToolResult {
                    content,
                    content_kind: Some(ToolResultContentKind::ContentBlocks),
                    ..
                }
                | ContentBlock::ServerToolResult {
                    content,
                    content_kind: Some(ToolResultContentKind::ContentBlocks),
                    ..
                } => {
                    let mut nested = Vec::<ContentBlock>::deserialize(&*content)
                        .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                    materialize_blocks(
                        access,
                        &mut nested,
                        protocol,
                        transfers,
                        inline_registry.as_deref_mut(),
                        image_slot_cursor,
                    )
                    .await?;
                    *content = serde_json::to_value(nested)
                        .map_err(|e| ArtifactError::Invalid(e.to_string()))?;
                }
                _ => {}
            }
        }
        // 传输源会变成 base64 或临时下载地址；稳定引用只补到本次交付副本，不写回历史。
        if !references.is_empty() {
            blocks.push(ContentBlock::Text {
                text: references.into(),
                cache_control: None,
            });
        }
        Ok(())
    })
}

async fn materialize_source(
    access: &ArtifactAccess<'_>,
    source: &mut MediaSource,
    protocol: Option<ProtocolId>,
    kind: AttachmentKind,
    transfers: &mut Vec<(String, ArtifactId)>,
    inline_registry: Option<&mut super::inline_registry::InlineMediaRegistry>,
    override_artifact_id: Option<&ArtifactId>,
) -> Result<Option<MediaSource>, ArtifactError> {
    // Url 与 Artifact 形式的 FileId 走同一条交付路径；供应商自己的 file id 原样透传。
    let Some(reference) = artifact_reference(source) else {
        return Ok(None);
    };
    let source_id = ArtifactId::from_reference(reference)?;
    // 文件块也能携带音频，按与 StraviaRead 相同的实际 MIME 裁剪提示。
    // 压缩后仍返回原始源引用而非衍生物，且不复制引用字符串。
    let hint_allowed = |mime: &str| {
        if super::audio_mime(mime) {
            access.read_scope.audio()
        } else if super::image_mime(mime) || stravia_media::documents::is_office_document(mime) {
            access.read_scope.image()
        } else {
            access.read_scope.basic()
        }
    };
    let id = override_artifact_id
        .cloned()
        .unwrap_or_else(|| source_id.clone());
    let keep_source_alive = id != source_id;
    let target = protocol.map(|protocol| protocol.protocol);
    // 能力表在 protocol-codec；无共享标准 endpoint 时，向 guest 提供 canonical bytes，
    // 不能假定其支持 URL。
    let delivery = target.map_or(
        AttachmentDelivery {
            url: false,
            inline: true,
        },
        |target| attachment_delivery(target, kind),
    );
    if let Some(target) = target
        && access.settings.external_signed_downloads
        && delivery.url
    {
        let download = access
            .store
            .download(access.principal, &id, access.retention, access.settings)
            .await?;
        // 协议只接受特定 MIME 的 URL 时（例如 Anthropic 只接受 PDF），退回内联。
        if url_media_type_supported(target, kind, &download.artifact.mime_type) {
            if download
                .expires_at
                .saturating_sub(chrono::Utc::now().timestamp_millis())
                < 300_000
            {
                return Err(ArtifactError::Invalid(
                    "Artifact download cannot retain five minutes of validity".into(),
                ));
            }
            transfers.push((download.url.clone(), id));
            let original = std::mem::replace(source, MediaSource::Url(download.url));
            return Ok(hint_allowed(&download.artifact.mime_type).then_some(original));
        }
    }
    if !delivery.inline {
        return Err(ArtifactError::Invalid(format!(
            "Target protocol cannot represent {} attachment",
            kind.as_str()
        )));
    }
    if let Some(registry) = inline_registry {
        let reader = access.store.open(access.principal, &id).await?;
        if let Some(target) = target
            && !inline_media_type_supported(target, kind, &reader.artifact.mime_type)
        {
            return Err(ArtifactError::Invalid(format!(
                "Target protocol does not accept {} as inline {} input",
                reader.artifact.mime_type,
                kind.as_str()
            )));
        }
        access
            .store
            .extend_retention(access.principal, &id, access.retention)
            .await?;
        if keep_source_alive {
            access
                .store
                .extend_retention(access.principal, &source_id, access.retention)
                .await?;
        }
        let token = registry.register(
            id,
            reader.artifact.size,
            Arc::clone(&access.store_arc),
            access.principal.clone(),
            access.retention,
        );
        let annotate = hint_allowed(&reader.artifact.mime_type);
        let inline = MediaSource::Base64 {
            media_type: reader.artifact.mime_type,
            data: token,
        };
        let original = std::mem::replace(source, inline);
        return Ok(annotate.then_some(original));
    }
    let (artifact, bytes) = access
        .store
        .read_bytes(access.principal, &id, access.retention)
        .await?;
    if keep_source_alive {
        access
            .store
            .extend_retention(access.principal, &source_id, access.retention)
            .await?;
    }
    if let Some(target) = target
        && !inline_media_type_supported(target, kind, &artifact.mime_type)
    {
        return Err(ArtifactError::Invalid(format!(
            "Target protocol does not accept {} as inline {} input",
            artifact.mime_type,
            kind.as_str()
        )));
    }
    let annotate = hint_allowed(&artifact.mime_type);
    let inline = MediaSource::Base64 {
        media_type: artifact.mime_type,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    let original = std::mem::replace(source, inline);
    Ok(annotate.then_some(original))
}
