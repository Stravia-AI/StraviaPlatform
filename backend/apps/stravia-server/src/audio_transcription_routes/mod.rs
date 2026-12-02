//! Thin Axum HTTP adapter for `POST /v1/audio/transcriptions`.
//!
//! - Enforces the exact 25 MiB single-file upload boundary via streaming `multipart/form-data`
//!   directly into `Gateway::ephemeral_transfer_store()` (never into `ArtifactStore`).
//! - Bypasses `CompressionLayer` so SSE streaming responses are delivered immediately.
//! - Delegates all auth, policy, validation, routing, observation, billing, and Worker
//!   execution to `stravia_core::audio_transcription`.

#[cfg(test)]
mod tests;

use std::collections::VecDeque;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::StreamExt;
use stravia_core::Gateway;
use stravia_core::audio_transcription::{
    AudioPartMetadata, AudioSniffError, AudioTranscriptionDelivery, AudioTranscriptionError,
    AudioTranscriptionFormFields, AudioTranscriptionRequest, MAX_AUDIO_TRANSCRIPTION_BYTES,
    execute_gateway_transcription, validate_and_sniff_audio,
};
use stravia_core::worker::EphemeralStagingGuard;
use stravia_core::worker::crypto::{Sha256Hasher, new_uuid_v7};
use stravia_runtime_contract::CancellationToken;
use stravia_worker_contract::{SttResponseFormat, TimestampGranularity};
use tokio::io::{AsyncWriteExt, BufWriter};

/// Maximum total multipart request body size: 25 MiB audio + 2 MiB form/header overhead.
const MAX_MULTIPART_TOTAL_BYTES: u64 = MAX_AUDIO_TRANSCRIPTION_BYTES + 2 * 1024 * 1024;
const MAX_PART_HEADER_BYTES: usize = 16 * 1024;
const MAX_TEXT_FIELD_BYTES: usize = 1024 * 1024;
const SNIFF_HEAD_BYTES: usize = 64 * 1024;
const SNIFF_TAIL_BYTES: usize = 64 * 1024;

pub(crate) fn create_router(gateway: Gateway) -> Router {
    Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(audio_transcriptions_handler).layer(DefaultBodyLimit::disable()),
        )
        .with_state(gateway)
}

fn error_response(err: &AudioTranscriptionError) -> Response {
    let status =
        StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = (status, Json(err.to_openai_error_json())).into_response();
    if let Some(retry_after) = err.retry_after_secs()
        && let Ok(val) = HeaderValue::from_str(&retry_after.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

fn extract_client_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let mut parts = auth.split_whitespace();
        if let (Some(scheme), Some(token), None) = (parts.next(), parts.next(), parts.next())
            && scheme.eq_ignore_ascii_case("Bearer")
            && !token.is_empty()
        {
            return Some(token.to_owned());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_multipart_boundary(content_type: Option<&str>) -> Result<String, AudioTranscriptionError> {
    let raw = content_type.ok_or_else(|| {
        AudioTranscriptionError::invalid_request(
            None,
            "invalid_content_type",
            "Content-Type must be multipart/form-data with a boundary parameter",
        )
    })?;
    let mut parts = raw.split(';');
    let essence = parts.next().unwrap_or_default().trim();
    if !essence.eq_ignore_ascii_case("multipart/form-data") {
        return Err(AudioTranscriptionError::invalid_request(
            None,
            "invalid_content_type",
            format!("Expected multipart/form-data, got '{essence}'"),
        ));
    }
    for param in parts {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("boundary")
        {
            let val = v.trim();
            let unquoted = val
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(val)
                .trim();
            if !unquoted.is_empty() && unquoted.len() <= 200 {
                return Ok(unquoted.to_owned());
            }
        }
    }
    Err(AudioTranscriptionError::invalid_request(
        None,
        "missing_boundary",
        "multipart/form-data Content-Type is missing a boundary parameter",
    ))
}

struct PartHeaders {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
}

fn parse_part_headers(raw: &[u8]) -> Result<PartHeaders, AudioTranscriptionError> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        AudioTranscriptionError::invalid_request(
            None,
            "invalid_multipart",
            "multipart part headers must be valid UTF-8",
        )
    })?;
    let mut name: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut content_type: Option<String> = None;

    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((hdr_name, hdr_val)) = line.split_once(':') else {
            continue;
        };
        let hdr_name = hdr_name.trim();
        let hdr_val = hdr_val.trim();
        if hdr_name.eq_ignore_ascii_case("content-disposition") {
            for param in hdr_val.split(';').skip(1) {
                let param = param.trim();
                if let Some((k, v)) = param.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    let unquoted = v
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .unwrap_or(v);
                    if k.eq_ignore_ascii_case("name") {
                        name = Some(unquoted.to_owned());
                    } else if k.eq_ignore_ascii_case("filename") {
                        filename = Some(unquoted.to_owned());
                    }
                }
            }
        } else if hdr_name.eq_ignore_ascii_case("content-type") && !hdr_val.is_empty() {
            content_type = Some(hdr_val.to_owned());
        }
    }

    let name = name.ok_or_else(|| {
        AudioTranscriptionError::invalid_request(
            None,
            "invalid_multipart",
            "multipart part is missing Content-Disposition name",
        )
    })?;

    Ok(PartHeaders {
        name,
        filename,
        content_type,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = find_subslice(buf, b"\r\n\r\n") {
        return Some((pos, 4));
    }
    if let Some(pos) = find_subslice(buf, b"\n\n") {
        return Some((pos, 2));
    }
    None
}

fn parse_response_format(raw: &str) -> SttResponseFormat {
    match raw.trim() {
        "json" => SttResponseFormat::Json,
        "text" => SttResponseFormat::Text,
        "verbose_json" => SttResponseFormat::VerboseJson,
        "srt" => SttResponseFormat::Srt,
        "vtt" => SttResponseFormat::Vtt,
        "diarized_json" => SttResponseFormat::DiarizedJson,
        _ => SttResponseFormat::Unknown,
    }
}

fn parse_timestamp_granularity(raw: &str) -> TimestampGranularity {
    match raw.trim() {
        "segment" => TimestampGranularity::Segment,
        "word" => TimestampGranularity::Word,
        _ => TimestampGranularity::Unknown,
    }
}

fn parse_bool_field(field: &str, raw: &str) -> Result<bool, AudioTranscriptionError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(AudioTranscriptionError::invalid_request(
            Some(field.to_owned()),
            "invalid_value",
            format!("Invalid boolean value '{other}' for '{field}'"),
        )),
    }
}

fn apply_text_field(
    fields: &mut AudioTranscriptionFormFields,
    name: &str,
    value: String,
) -> Result<(), AudioTranscriptionError> {
    match name {
        "model" => fields.model = value.trim().to_owned(),
        "language" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.language = Some(v.to_owned());
            }
        }
        "languages[]" | "languages" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.languages.push(v.to_owned());
            }
        }
        "prompt" => {
            if !value.is_empty() {
                fields.prompt = Some(value);
            }
        }
        "keywords[]" | "keywords" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.keywords.push(v.to_owned());
            }
        }
        "response_format" => {
            fields.response_format = parse_response_format(&value);
        }
        "temperature" => {
            let parsed = value.trim().parse::<f32>().map_err(|_| {
                AudioTranscriptionError::invalid_request(
                    Some("temperature".to_owned()),
                    "invalid_value",
                    "temperature must be a valid number",
                )
            })?;
            fields.temperature = Some(parsed);
        }
        "timestamp_granularities[]" | "timestamp_granularities" => {
            let v = value.trim();
            if !v.is_empty() {
                fields
                    .timestamp_granularities
                    .push(parse_timestamp_granularity(v));
            }
        }
        "stream" => {
            fields.stream = parse_bool_field("stream", &value)?;
        }
        "chunking_strategy" => {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                let json_val = if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    serde_json::from_str::<serde_json::Value>(trimmed).map_err(|_| {
                        AudioTranscriptionError::invalid_request(
                            Some("chunking_strategy".to_owned()),
                            "invalid_value",
                            "chunking_strategy must be 'auto' or a valid JSON object",
                        )
                    })?
                } else {
                    serde_json::Value::String(trimmed.to_owned())
                };
                fields.chunking_strategy = Some(json_val);
            }
        }
        "include[]" | "include" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.include.push(v.to_owned());
            }
        }
        "known_speaker_names[]" | "known_speaker_names" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.known_speaker_names.push(v.to_owned());
            }
        }
        "known_speaker_references[]" | "known_speaker_references" => {
            let v = value.trim();
            if !v.is_empty() {
                fields.known_speaker_references.push(v.to_owned());
            }
        }
        other => {
            return Err(AudioTranscriptionError::unsupported_parameter(
                Some(other.to_owned()),
                format!("Unsupported multipart form field '{other}'"),
            ));
        }
    }
    Ok(())
}

struct ParsedMultipartUpload {
    fields: AudioTranscriptionFormFields,
    audio: AudioPartMetadata,
    ephemeral_key: String,
    sha256: String,
}

async fn read_more_multipart(
    buf: &mut Vec<u8>,
    total: &mut u64,
    eof: &mut bool,
    stream: &mut axum::body::BodyDataStream,
) -> Result<bool, AudioTranscriptionError> {
    if *eof {
        return Ok(false);
    }
    match stream.next().await {
        Some(Ok(chunk)) => {
            *total = total.saturating_add(chunk.len() as u64);
            if *total > MAX_MULTIPART_TOTAL_BYTES {
                return Err(AudioTranscriptionError::PayloadTooLarge {
                    max_bytes: MAX_AUDIO_TRANSCRIPTION_BYTES,
                    message: format!(
                        "Multipart request exceeds maximum allowed size (audio file limit is {MAX_AUDIO_TRANSCRIPTION_BYTES} bytes)"
                    ),
                });
            }
            buf.extend_from_slice(&chunk);
            Ok(true)
        }
        Some(Err(err)) => Err(AudioTranscriptionError::invalid_request(
            None,
            "stream_error",
            format!("Failed to read multipart request body: {err}"),
        )),
        None => {
            *eof = true;
            Ok(false)
        }
    }
}

async fn parse_multipart_streaming(
    gateway: &Gateway,
    boundary: &str,
    body: Body,
) -> Result<ParsedMultipartUpload, AudioTranscriptionError> {
    let mut data_stream = body.into_data_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut total_received: u64 = 0;
    let mut eof = false;

    let mut fields = AudioTranscriptionFormFields::default();
    let mut committed_file: Option<(AudioPartMetadata, String, String)> = None;

    macro_rules! fail_and_cleanup {
        ($err:expr) => {{
            if let Some((_, key, _)) = &committed_file
                && let Err(cleanup_err) = gateway.ephemeral_transfer_store().delete_key(key).await
            {
                tracing::warn!(
                    ephemeral_key = %key,
                    error = ?cleanup_err,
                    "failed to clean ephemeral audio payload after multipart parse error"
                );
            }
            return Err($err);
        }};
    }

    let first_marker = format!("--{boundary}").into_bytes();
    let crlf_marker = format!("\r\n--{boundary}").into_bytes();
    let lf_marker = format!("\n--{boundary}").into_bytes();

    // 1. Locate initial boundary `--<boundary>`
    loop {
        if let Some(pos) = find_subslice(&buf, &first_marker) {
            let after = pos + first_marker.len();
            if buf.len() >= after + 2 {
                if &buf[after..after + 2] == b"--" {
                    fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                        Some("file".to_owned()),
                        "missing_required_parameter",
                        "Missing required parameter: 'file'",
                    ));
                }
                if &buf[after..after + 2] == b"\r\n" {
                    buf.drain(..after + 2);
                    break;
                }
                if buf[after] == b'\n' {
                    buf.drain(..after + 1);
                    break;
                }
            }
        }
        if buf.len() > MAX_PART_HEADER_BYTES {
            fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                None,
                "invalid_multipart",
                "Could not locate initial multipart boundary",
            ));
        }
        match read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream).await {
            Ok(true) => {}
            Ok(false) => {
                fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                    None,
                    "invalid_multipart",
                    "Unexpected EOF before initial multipart boundary",
                ));
            }
            Err(err) => fail_and_cleanup!(err),
        }
    }

    // 2. Parse each part
    'parts: loop {
        // Read part headers
        let headers = loop {
            if let Some((hdr_end, sep_len)) = find_header_end(&buf) {
                let raw_hdrs = buf[..hdr_end].to_vec();
                buf.drain(..hdr_end + sep_len);
                match parse_part_headers(&raw_hdrs) {
                    Ok(h) => break h,
                    Err(err) => fail_and_cleanup!(err),
                }
            }
            if buf.len() > MAX_PART_HEADER_BYTES {
                fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                    None,
                    "invalid_multipart",
                    "Multipart part headers exceed maximum length",
                ));
            }
            match read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                        None,
                        "invalid_multipart",
                        "Unexpected EOF while reading multipart part headers",
                    ));
                }
                Err(err) => fail_and_cleanup!(err),
            }
        };

        let is_file = headers.name == "file";
        if is_file && committed_file.is_some() {
            fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                Some("file".to_owned()),
                "invalid_multipart",
                "Duplicate 'file' part in multipart/form-data",
            ));
        }

        let mut staging: Option<(
            EphemeralStagingGuard,
            BufWriter<tokio::fs::File>,
            Sha256Hasher,
            u64,
            Vec<u8>,
            VecDeque<u8>,
        )> = if is_file {
            match gateway
                .ephemeral_transfer_store()
                .create_staging_file()
                .await
            {
                Ok((guard, file)) => Some((
                    guard,
                    BufWriter::new(file),
                    Sha256Hasher::new(),
                    0u64,
                    Vec::with_capacity(SNIFF_HEAD_BYTES.min(8192)),
                    VecDeque::with_capacity(SNIFF_TAIL_BYTES.min(8192)),
                )),
                Err(err) => fail_and_cleanup!(AudioTranscriptionError::Internal(err.to_string())),
            }
        } else {
            None
        };
        let mut text_buf: Vec<u8> = Vec::new();

        // Stream part body until `\r\n--<boundary>` or `\n--<boundary>`
        let holdback = crlf_marker.len();
        let is_final_part = loop {
            let found = find_subslice(&buf, &crlf_marker)
                .map(|p| (p, crlf_marker.len()))
                .or_else(|| find_subslice(&buf, &lf_marker).map(|p| (p, lf_marker.len())));

            if let Some((delim_pos, delim_len)) = found {
                // Need at least 2 bytes after marker to distinguish `--` (end) vs `\r\n` / `\n`
                let after = delim_pos + delim_len;
                if buf.len() < after + 2 && !eof {
                    match read_more_multipart(
                        &mut buf,
                        &mut total_received,
                        &mut eof,
                        &mut data_stream,
                    )
                    .await
                    {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(err) => {
                            if let Some((mut guard, writer, ..)) = staging.take() {
                                drop(writer);
                                guard.cleanup().await;
                            }
                            fail_and_cleanup!(err);
                        }
                    }
                }

                // Flush remaining part bytes up to `delim_pos`
                let final_slice = &buf[..delim_pos];
                if let Some((guard, writer, hasher, size, head, tail)) = staging.as_mut() {
                    let next = size.saturating_add(final_slice.len() as u64);
                    if next > MAX_AUDIO_TRANSCRIPTION_BYTES {
                        let (mut g, w, ..) = staging.take().unwrap();
                        drop(w);
                        g.cleanup().await;
                        fail_and_cleanup!(AudioTranscriptionError::PayloadTooLarge {
                            max_bytes: MAX_AUDIO_TRANSCRIPTION_BYTES,
                            message: format!(
                                "Audio file exceeds maximum allowed size of {MAX_AUDIO_TRANSCRIPTION_BYTES} bytes (25 MB)"
                            ),
                        });
                    }
                    *size = next;
                    hasher.update(final_slice);
                    record_head_tail(head, tail, final_slice);
                    if let Err(err) = writer.write_all(final_slice).await {
                        let (mut g, w, ..) = staging.take().unwrap();
                        drop(w);
                        g.cleanup().await;
                        fail_and_cleanup!(AudioTranscriptionError::Internal(err.to_string()));
                    }
                    let _ = guard;
                } else {
                    if text_buf.len().saturating_add(final_slice.len()) > MAX_TEXT_FIELD_BYTES {
                        fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                            Some(headers.name.clone()),
                            "field_too_large",
                            format!("Form field '{}' exceeds maximum length", headers.name),
                        ));
                    }
                    text_buf.extend_from_slice(final_slice);
                }

                let is_end = buf.len() >= after + 2 && &buf[after..after + 2] == b"--";
                if is_end {
                    buf.drain(..after + 2);
                } else if buf.len() >= after + 2 && &buf[after..after + 2] == b"\r\n" {
                    buf.drain(..after + 2);
                } else if buf.len() >= after + 1 && buf[after] == b'\n' {
                    buf.drain(..after + 1);
                } else {
                    buf.drain(..after);
                }
                break is_end;
            }

            // No delimiter found yet: flush safe prefix leaving `holdback` bytes
            if buf.len() > holdback {
                let flush_len = buf.len() - holdback;
                let chunk = &buf[..flush_len];
                if let Some((_, writer, hasher, size, head, tail)) = staging.as_mut() {
                    let next = size.saturating_add(chunk.len() as u64);
                    if next > MAX_AUDIO_TRANSCRIPTION_BYTES {
                        let (mut g, w, ..) = staging.take().unwrap();
                        drop(w);
                        g.cleanup().await;
                        fail_and_cleanup!(AudioTranscriptionError::PayloadTooLarge {
                            max_bytes: MAX_AUDIO_TRANSCRIPTION_BYTES,
                            message: format!(
                                "Audio file exceeds maximum allowed size of {MAX_AUDIO_TRANSCRIPTION_BYTES} bytes (25 MB)"
                            ),
                        });
                    }
                    *size = next;
                    hasher.update(chunk);
                    record_head_tail(head, tail, chunk);
                    if let Err(err) = writer.write_all(chunk).await {
                        let (mut g, w, ..) = staging.take().unwrap();
                        drop(w);
                        g.cleanup().await;
                        fail_and_cleanup!(AudioTranscriptionError::Internal(err.to_string()));
                    }
                } else {
                    if text_buf.len().saturating_add(chunk.len()) > MAX_TEXT_FIELD_BYTES {
                        fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                            Some(headers.name.clone()),
                            "field_too_large",
                            format!("Form field '{}' exceeds maximum length", headers.name),
                        ));
                    }
                    text_buf.extend_from_slice(chunk);
                }
                buf.drain(..flush_len);
            }

            match read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    if let Some((mut g, w, ..)) = staging.take() {
                        drop(w);
                        g.cleanup().await;
                    }
                    fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                        None,
                        "invalid_multipart",
                        "Unexpected EOF before closing multipart boundary",
                    ));
                }
                Err(err) => {
                    if let Some((mut g, w, ..)) = staging.take() {
                        drop(w);
                        g.cleanup().await;
                    }
                    fail_and_cleanup!(err);
                }
            }
        };

        if let Some((mut guard, mut writer, hasher, size_bytes, head, tail)) = staging {
            if let Err(err) = writer.flush().await {
                drop(writer);
                guard.cleanup().await;
                fail_and_cleanup!(AudioTranscriptionError::Internal(err.to_string()));
            }
            drop(writer);

            let tail_vec: Vec<u8> = tail.into_iter().collect();
            let sniffed = match validate_and_sniff_audio(
                headers.filename.as_deref(),
                headers.content_type.as_deref(),
                &head,
                Some(&tail_vec),
                size_bytes,
            ) {
                Ok(s) => s,
                Err(err) => {
                    guard.cleanup().await;
                    let mapped = match err {
                        AudioSniffError::PayloadTooLarge { max_bytes } => {
                            AudioTranscriptionError::PayloadTooLarge {
                                max_bytes,
                                message: err.to_string(),
                            }
                        }
                        other => AudioTranscriptionError::invalid_request(
                            Some("file".to_owned()),
                            "invalid_audio_file",
                            other.to_string(),
                        ),
                    };
                    fail_and_cleanup!(mapped);
                }
            };

            let sha256 = hasher.finish_hex();
            let stored = match gateway
                .ephemeral_transfer_store()
                .commit_staging_file(&mut guard, size_bytes, sha256)
                .await
            {
                Ok(s) => s,
                Err(err) => fail_and_cleanup!(AudioTranscriptionError::Internal(err.to_string())),
            };

            let meta = AudioPartMetadata {
                field_name: headers.name,
                filename: headers.filename,
                declared_mime: headers.content_type,
                sniffed_mime: sniffed.sniffed_mime.to_owned(),
                size_bytes: stored.size_bytes,
                estimated_duration_ms: sniffed.estimated_duration_ms,
            };
            committed_file = Some((meta, stored.ephemeral_key, stored.sha256));
        } else {
            let value = match String::from_utf8(text_buf) {
                Ok(s) => s,
                Err(_) => fail_and_cleanup!(AudioTranscriptionError::invalid_request(
                    Some(headers.name.clone()),
                    "invalid_utf8",
                    format!("Form field '{}' must be valid UTF-8", headers.name),
                )),
            };
            if let Err(err) = apply_text_field(&mut fields, &headers.name, value) {
                fail_and_cleanup!(err);
            }
        }

        if is_final_part {
            break 'parts;
        }
    }

    let Some((audio, ephemeral_key, sha256)) = committed_file else {
        return Err(AudioTranscriptionError::invalid_request(
            Some("file".to_owned()),
            "missing_required_parameter",
            "Missing required parameter: 'file'",
        ));
    };

    Ok(ParsedMultipartUpload {
        fields,
        audio,
        ephemeral_key,
        sha256,
    })
}

fn record_head_tail(head: &mut Vec<u8>, tail: &mut VecDeque<u8>, chunk: &[u8]) {
    if head.len() < SNIFF_HEAD_BYTES {
        let take = (SNIFF_HEAD_BYTES - head.len()).min(chunk.len());
        head.extend_from_slice(&chunk[..take]);
    }
    if chunk.len() >= SNIFF_TAIL_BYTES {
        tail.clear();
        tail.extend(&chunk[chunk.len() - SNIFF_TAIL_BYTES..]);
    } else {
        let overflow = tail
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(SNIFF_TAIL_BYTES);
        for _ in 0..overflow {
            tail.pop_front();
        }
        tail.extend(chunk);
    }
}

async fn audio_transcriptions_handler(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let boundary = match parse_multipart_boundary(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
    ) {
        Ok(b) => b,
        Err(err) => return error_response(&err),
    };

    let parsed = match parse_multipart_streaming(&gateway, &boundary, body).await {
        Ok(p) => p,
        Err(err) => return error_response(&err),
    };

    let raw_credential = extract_client_api_key(&headers);
    let request_headers: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_owned(), vs.to_owned()))
        })
        .collect();

    let req = AudioTranscriptionRequest {
        request_id: new_uuid_v7(),
        fields: parsed.fields,
        audio: parsed.audio,
        ephemeral_key: parsed.ephemeral_key,
        sha256: parsed.sha256,
        request_headers,
    };

    let cancellation = CancellationToken::new();
    match execute_gateway_transcription(&gateway, raw_credential, req, cancellation).await {
        Ok(AudioTranscriptionDelivery::Complete(completed)) => {
            let ct = HeaderValue::from_str(&completed.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/json"));
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(completed.body))
                .expect("valid transcription response")
        }
        Ok(AudioTranscriptionDelivery::Stream(stream)) => {
            let byte_stream = stream.map(|item| match item {
                Ok(ev) => Ok::<Bytes, std::io::Error>(Bytes::from(ev.to_sse_frame())),
                Err(err) => {
                    let frame = format!("event: error\ndata: {}\n\n", err.to_openai_error_json());
                    Ok(Bytes::from(frame))
                }
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("x-accel-buffering", "no")
                .body(Body::from_stream(byte_stream))
                .expect("valid transcription SSE response")
        }
        Err(err) => error_response(&err),
    }
}
