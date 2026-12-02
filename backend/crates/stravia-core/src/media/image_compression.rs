//! Deterministic, hash-cached outbound inline image compression for proxy inference.
//!
//! Operates strictly on per-attempt delivery views during `materialize_request`:
//! - Never mutates logical conversation history or original Artifacts.
//! - Reuses `MediaDerivativeStore` keyed by `(principal, source_artifact_id, profile_key)`
//!   so identical images produce byte-identical JPEG outputs across turns.
//! - Supports two composable policies controlled by `ImageCompressionSettings`:
//!   1. `tool_results_static`: deterministically compresses over-threshold images in
//!      `tool_result` / `function_call_output` blocks from their first appearance
//!      (zero prompt-cache churn; user-uploaded images remain lossless).
//!   2. `budget_watermark`: dual-watermark hysteresis over total inline image bytes.
//!      Already-cached historical derivatives are reused first so turns below
//!      `trigger_total_bytes` keep a stable prefix; once total bytes exceed
//!      `trigger_total_bytes`, historical turns older than `keep_recent_turns` are
//!      batch-compressed (tool images before user images, oldest first) until total
//!      bytes drop to or below `target_total_bytes`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use stravia_media::{
    ImageNormalizeOptions, MediaDerivativeStore, ProfileDerivativeLookup,
    normalize_image_with_options_until,
};
use stravia_runtime_contract::artifact::{ArtifactId, ArtifactStore, ImageCompressionSettings};
use stravia_runtime_contract::protocol::ir::{
    AiItem, ContentBlock, DocumentSource, MediaSource, MessageContent, Role, ToolResultContentKind,
};
use stravia_runtime_contract::{CancellationToken, Principal};
use tokio::sync::Semaphore;

const MAX_PARALLEL_COMPRESSIONS: usize = 4;
const PER_IMAGE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROXY_COMPRESS_SOURCE_BYTES: usize = 50 * 1024 * 1024;
const MAX_PROXY_COMPRESS_DERIVATIVE_BYTES: usize = 50 * 1024 * 1024;
const ARTIFACT_SCHEME: &str = "stravia://";

#[derive(Debug)]
struct ImageSlot {
    slot_index: usize,
    source_id: ArtifactId,
    is_tool_result: bool,
    turn_from_end: u32,
    source_size: u64,
    source_mime: String,
    resolved_id: ArtifactId,
    resolved_size: u64,
    evaluated: bool,
}

#[derive(Debug)]
struct RawSlot {
    slot_index: usize,
    source_id: ArtifactId,
    is_tool_result: bool,
    turn_index: u32,
}

fn is_compressible_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/jpeg" | "image/png" | "image/webp"
    )
}

fn artifact_reference(source: &MediaSource) -> Option<&str> {
    match source {
        MediaSource::Url(reference) => Some(reference),
        MediaSource::FileId { file_id, .. } if file_id.starts_with(ARTIFACT_SCHEME) => {
            Some(file_id)
        }
        _ => None,
    }
}

fn collect_blocks(
    blocks: &[ContentBlock],
    in_tool_result: bool,
    turn_index: u32,
    slot_cursor: &mut usize,
    out: &mut Vec<RawSlot>,
) {
    for block in blocks {
        match block {
            ContentBlock::Image { source, .. } => {
                if let Some(reference) = artifact_reference(source) {
                    let slot_index = *slot_cursor;
                    *slot_cursor += 1;
                    if let Ok(source_id) = ArtifactId::from_reference(reference) {
                        out.push(RawSlot {
                            slot_index,
                            source_id,
                            is_tool_result: in_tool_result,
                            turn_index,
                        });
                    }
                }
            }
            ContentBlock::Document {
                source: DocumentSource::Blocks { content },
                ..
            }
            | ContentBlock::SearchResult { content, .. } => {
                collect_blocks(content, in_tool_result, turn_index, slot_cursor, out);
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
                if let Ok(nested) = Vec::<ContentBlock>::deserialize(content) {
                    collect_blocks(&nested, true, turn_index, slot_cursor, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_raw_slots(items: &[AiItem]) -> (Vec<RawSlot>, u32) {
    let mut raw = Vec::new();
    let mut slot_cursor = 0usize;
    let mut turn_index = 0u32;
    let mut seen_user = false;

    for item in items {
        if matches!(item.role, Role::User) {
            if seen_user {
                turn_index = turn_index.saturating_add(1);
            }
            seen_user = true;
        }
        let item_is_tool = matches!(item.role, Role::Tool);
        if let MessageContent::Blocks(blocks) = &item.content {
            collect_blocks(blocks, item_is_tool, turn_index, &mut slot_cursor, &mut raw);
        }
    }
    (raw, turn_index)
}

/// Computes per-slot `ArtifactId` overrides (keyed by DFS image slot index) for
/// outbound inline delivery. Returns an empty map when compression is disabled,
/// unavailable, or no image meets policy criteria.
pub(crate) async fn plan_image_compression(
    gateway: &crate::Gateway,
    principal: &Principal,
    items: &[AiItem],
    settings: &ImageCompressionSettings,
    retention: Duration,
    cancellation: &CancellationToken,
) -> HashMap<usize, ArtifactId> {
    if !settings.enabled || (!settings.tool_results_static && !settings.budget_watermark) {
        return HashMap::new();
    }
    let Some(derivative_store) = gateway.media_derivatives.clone() else {
        return HashMap::new();
    };
    let Some(artifact_store) = gateway.artifact_store.clone() else {
        return HashMap::new();
    };
    let artifact_store: Arc<dyn ArtifactStore> = artifact_store;

    let (raw_slots, max_turn) = collect_raw_slots(items);
    if raw_slots.is_empty() {
        return HashMap::new();
    }

    // Inspect unique artifact metadata once.
    let mut metadata_cache: HashMap<ArtifactId, (u64, String)> = HashMap::new();
    for raw in &raw_slots {
        if metadata_cache.contains_key(&raw.source_id) {
            continue;
        }
        match artifact_store.open(principal, &raw.source_id).await {
            Ok(reader) => {
                metadata_cache.insert(
                    raw.source_id.clone(),
                    (reader.artifact.size, reader.artifact.mime_type),
                );
            }
            Err(error) => {
                tracing::debug!(
                    artifact_id = %raw.source_id.as_str(),
                    %error,
                    "skipping image compression metadata inspect; falling back to original"
                );
            }
        }
    }

    let mut slots: Vec<ImageSlot> = raw_slots
        .into_iter()
        .filter_map(|raw| {
            let (size, mime) = metadata_cache.get(&raw.source_id)?;
            if !is_compressible_mime(mime) {
                return None;
            }
            Some(ImageSlot {
                slot_index: raw.slot_index,
                source_id: raw.source_id.clone(),
                is_tool_result: raw.is_tool_result,
                turn_from_end: max_turn.saturating_sub(raw.turn_index),
                source_size: *size,
                source_mime: mime.clone(),
                resolved_id: raw.source_id,
                resolved_size: *size,
                evaluated: false,
            })
        })
        .collect();

    if slots.is_empty() {
        return HashMap::new();
    }

    let profile_key = settings.profile_key();
    let options = ImageNormalizeOptions {
        max_source_bytes: MAX_PROXY_COMPRESS_SOURCE_BYTES,
        max_derivative_bytes: MAX_PROXY_COMPRESS_DERIVATIVE_BYTES,
        max_edge: settings.max_edge,
        jpeg_quality: settings.jpeg_quality,
    };
    let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_COMPRESSIONS));
    let mut resolved_cache: HashMap<ArtifactId, (ArtifactId, u64)> = HashMap::new();

    // Pass 1: static deterministic compression for tool_result images >= min_source_bytes.
    if settings.tool_results_static {
        let mut tool_candidates: Vec<(ArtifactId, u64, String)> = Vec::new();
        let mut seen = HashSet::new();
        for slot in &slots {
            if slot.is_tool_result
                && slot.source_size >= settings.min_source_bytes
                && seen.insert(slot.source_id.clone())
            {
                tool_candidates.push((
                    slot.source_id.clone(),
                    slot.source_size,
                    slot.source_mime.clone(),
                ));
            }
        }

        if !tool_candidates.is_empty() {
            let results = compress_batch(
                &tool_candidates,
                &derivative_store,
                &artifact_store,
                principal,
                &profile_key,
                options,
                retention,
                cancellation,
                &semaphore,
            )
            .await;
            resolved_cache.extend(results);
        }

        for slot in &mut slots {
            if slot.is_tool_result
                && slot.source_size >= settings.min_source_bytes
                && let Some((resolved_id, resolved_size)) = resolved_cache.get(&slot.source_id)
            {
                slot.resolved_id = resolved_id.clone();
                slot.resolved_size = *resolved_size;
                slot.evaluated = true;
            }
        }
    }

    // Pass 2: budget_watermark with DB-backed hysteresis for historical turns.
    if settings.budget_watermark && !cancellation.is_cancelled() {
        // 2a: Reuse already-cached derivatives for historical slots so turns below
        // `trigger_total_bytes` keep an identical prefix and never re-trigger.
        let mut lookup_ids: Vec<ArtifactId> = Vec::new();
        let mut seen_lookup = HashSet::new();
        for slot in &slots {
            if !slot.evaluated
                && slot.turn_from_end >= settings.keep_recent_turns
                && slot.source_size >= settings.min_source_bytes
                && !resolved_cache.contains_key(&slot.source_id)
                && seen_lookup.insert(slot.source_id.clone())
            {
                lookup_ids.push(slot.source_id.clone());
            }
        }
        for id in lookup_ids {
            if cancellation.is_cancelled() {
                break;
            }
            match derivative_store
                .find_profile_derivative(principal, &id, &profile_key)
                .await
            {
                Ok(Some(lookup)) => {
                    let art = lookup.artifact();
                    resolved_cache.insert(id, (art.id.clone(), art.size));
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        artifact_id = %id.as_str(),
                        profile_key = %profile_key,
                        %error,
                        "failed to query cached proxy image derivative; keeping original"
                    );
                }
            }
        }
        for slot in &mut slots {
            if !slot.evaluated
                && slot.turn_from_end >= settings.keep_recent_turns
                && slot.source_size >= settings.min_source_bytes
                && let Some((resolved_id, resolved_size)) = resolved_cache.get(&slot.source_id)
            {
                slot.resolved_id = resolved_id.clone();
                slot.resolved_size = *resolved_size;
                slot.evaluated = true;
            }
        }

        // 2b: If total inline image bytes still exceed trigger high-watermark,
        // batch-compress remaining historical candidates until <= target_total_bytes.
        let mut total_bytes: u64 = slots.iter().map(|slot| slot.resolved_size).sum();
        if total_bytes > settings.trigger_total_bytes {
            let mut order: Vec<usize> = (0..slots.len())
                .filter(|&idx| {
                    let slot = &slots[idx];
                    !slot.evaluated
                        && slot.turn_from_end >= settings.keep_recent_turns
                        && slot.source_size >= settings.min_source_bytes
                })
                .collect();
            // Prioritize tool results over user uploads, then oldest turns first.
            order.sort_by(|&a, &b| {
                slots[b]
                    .is_tool_result
                    .cmp(&slots[a].is_tool_result)
                    .then_with(|| slots[b].turn_from_end.cmp(&slots[a].turn_from_end))
                    .then_with(|| slots[a].slot_index.cmp(&slots[b].slot_index))
            });

            let mut unique_queue: Vec<(ArtifactId, u64, String)> = Vec::new();
            let mut queued = HashSet::new();
            for idx in &order {
                let slot = &slots[*idx];
                if !resolved_cache.contains_key(&slot.source_id)
                    && queued.insert(slot.source_id.clone())
                {
                    unique_queue.push((
                        slot.source_id.clone(),
                        slot.source_size,
                        slot.source_mime.clone(),
                    ));
                }
            }

            for chunk in unique_queue.chunks(MAX_PARALLEL_COMPRESSIONS) {
                if total_bytes <= settings.target_total_bytes || cancellation.is_cancelled() {
                    break;
                }
                let results = compress_batch(
                    chunk,
                    &derivative_store,
                    &artifact_store,
                    principal,
                    &profile_key,
                    options,
                    retention,
                    cancellation,
                    &semaphore,
                )
                .await;
                resolved_cache.extend(results);
                for &idx in &order {
                    let slot = &mut slots[idx];
                    if !slot.evaluated
                        && let Some((resolved_id, resolved_size)) =
                            resolved_cache.get(&slot.source_id)
                    {
                        total_bytes = total_bytes
                            .saturating_sub(slot.resolved_size)
                            .saturating_add(*resolved_size);
                        slot.resolved_id = resolved_id.clone();
                        slot.resolved_size = *resolved_size;
                        slot.evaluated = true;
                    }
                }
            }
        }
    }

    slots
        .into_iter()
        .filter(|slot| slot.resolved_id != slot.source_id)
        .map(|slot| (slot.slot_index, slot.resolved_id))
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn compress_batch(
    candidates: &[(ArtifactId, u64, String)],
    derivative_store: &Arc<MediaDerivativeStore>,
    artifact_store: &Arc<dyn ArtifactStore>,
    principal: &Principal,
    profile_key: &str,
    options: ImageNormalizeOptions,
    retention: Duration,
    cancellation: &CancellationToken,
    semaphore: &Arc<Semaphore>,
) -> HashMap<ArtifactId, (ArtifactId, u64)> {
    let mut handles = Vec::with_capacity(candidates.len());
    for (source_id, source_size, source_mime) in candidates {
        let source_id = source_id.clone();
        let source_size = *source_size;
        let source_mime = source_mime.clone();
        let derivative_store = Arc::clone(derivative_store);
        let artifact_store = Arc::clone(artifact_store);
        let principal = principal.clone();
        let profile_key = profile_key.to_owned();
        let cancellation = cancellation.clone();
        let semaphore = Arc::clone(semaphore);

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return (source_id.clone(), (source_id, source_size));
            };
            let resolved = compress_or_lookup_one(
                &derivative_store,
                &artifact_store,
                &principal,
                &source_id,
                source_size,
                &source_mime,
                &profile_key,
                options,
                retention,
                &cancellation,
            )
            .await;
            (source_id, resolved)
        }));
    }

    let mut out = HashMap::with_capacity(handles.len());
    for handle in handles {
        if let Ok((source_id, resolved)) = handle.await {
            out.insert(source_id, resolved);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn compress_or_lookup_one(
    derivative_store: &MediaDerivativeStore,
    artifact_store: &Arc<dyn ArtifactStore>,
    principal: &Principal,
    source_id: &ArtifactId,
    source_size: u64,
    source_mime: &str,
    profile_key: &str,
    options: ImageNormalizeOptions,
    retention: Duration,
    cancellation: &CancellationToken,
) -> (ArtifactId, u64) {
    if cancellation.is_cancelled() {
        return (source_id.clone(), source_size);
    }
    match derivative_store
        .find_profile_derivative(principal, source_id, profile_key)
        .await
    {
        Ok(Some(lookup)) => {
            let art = lookup.artifact();
            return (art.id.clone(), art.size);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                artifact_id = %source_id.as_str(),
                profile_key,
                %error,
                "failed to read cached proxy image derivative; keeping original"
            );
            return (source_id.clone(), source_size);
        }
    }

    let (_, bytes) = match artifact_store
        .read_bytes(principal, source_id, retention)
        .await
    {
        Ok(data) => data,
        Err(error) => {
            tracing::warn!(
                artifact_id = %source_id.as_str(),
                %error,
                "failed to read source image for compression; keeping original"
            );
            return (source_id.clone(), source_size);
        }
    };

    let original_len = bytes.len();
    let mime = source_mime.to_owned();
    let worker_cancel = cancellation.clone();
    let deadline = Instant::now() + PER_IMAGE_TIMEOUT;

    let normalized = tokio::task::spawn_blocking(move || {
        normalize_image_with_options_until(&bytes, &mime, options, &worker_cancel, deadline)
    })
    .await;

    let normalized = match normalized {
        Ok(Ok(image)) => image,
        Ok(Err(error)) => {
            tracing::warn!(
                artifact_id = %source_id.as_str(),
                profile_key,
                ?error,
                "proxy image compression skipped; keeping original"
            );
            return (source_id.clone(), source_size);
        }
        Err(error) => {
            tracing::warn!(
                artifact_id = %source_id.as_str(),
                profile_key,
                %error,
                "proxy image compression worker panicked; keeping original"
            );
            return (source_id.clone(), source_size);
        }
    };

    if normalized.bytes.len() >= original_len {
        match derivative_store
            .record_keep_original(principal, source_id, profile_key)
            .await
        {
            Ok(lookup) => {
                let art = lookup.artifact();
                return (art.id.clone(), art.size);
            }
            Err(error) => {
                tracing::warn!(
                    artifact_id = %source_id.as_str(),
                    profile_key,
                    %error,
                    "failed to persist keep-original image marker; keeping original"
                );
                return (source_id.clone(), source_size);
            }
        }
    }

    match derivative_store
        .get_or_create_profile_derivative(
            principal,
            source_id,
            profile_key,
            normalized.bytes,
            retention,
            "image/jpeg",
        )
        .await
    {
        Ok(
            ProfileDerivativeLookup::Derivative(art) | ProfileDerivativeLookup::KeepOriginal(art),
        ) => (art.id, art.size),
        Err(error) => {
            tracing::warn!(
                artifact_id = %source_id.as_str(),
                profile_key,
                %error,
                "failed to persist proxy image derivative; keeping original"
            );
            (source_id.clone(), source_size)
        }
    }
}
