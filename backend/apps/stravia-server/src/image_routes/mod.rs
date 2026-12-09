//! Thin Axum HTTP adapter for OpenAI-compatible image endpoints:
//! - `POST /v1/images/generations` (JSON)
//! - `POST /v1/images/edits` (`multipart/form-data` streaming parser + JSON compatibility)
//!
//! Mounted outside `CompressionLayer` with dedicated body limits so large multipart
//! reference image uploads (up to 5 × 32 MiB) are validated cleanly with bounded memory.

#[cfg(test)]
mod tests;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bytes::Bytes;
use futures::StreamExt;
use serde::Deserialize;
use stravia_core::Gateway;
use stravia_core::media_generation::client::{
    ImageGatewayError, MAX_CLIENT_IMAGE_BYTES, MAX_CLIENT_REFERENCE_IMAGES,
    OpenAiImageEditRequest, OpenAiImageGenerateRequest, RawReferenceImage,
    parse_json_reference_image,
};
use stravia_runtime_contract::CancellationToken;

const MAX_GENERATE_JSON_BYTES: usize = 1024 * 1024;
/// Up to 5 reference images × 32 MiB + 10 MiB multipart/JSON framing overhead.
const MAX_EDIT_MULTIPART_BYTES: u64 =
    (MAX_CLIENT_IMAGE_BYTES as u64) * (MAX_CLIENT_REFERENCE_IMAGES as u64) + 10 * 1024 * 1024;
/// Base64-encoded JSON body for 5 × 32 MiB images (~214 MiB) + overhead.
const MAX_EDIT_JSON_BYTES: usize =
    (MAX_CLIENT_IMAGE_BYTES.div_ceil(3) * 4) * MAX_CLIENT_REFERENCE_IMAGES + 4 * 1024 * 1024;
const MAX_PART_HEADER_BYTES: usize = 16 * 1024;
const MAX_TEXT_FIELD_BYTES: usize = 1024 * 1024;

struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

pub(crate) fn create_router(gateway: Gateway) -> Router {
    let generate_router = Router::new()
        .route("/v1/images/generations", post(images_generations_handler))
        .layer(DefaultBodyLimit::max(MAX_GENERATE_JSON_BYTES));
    let edit_router = Router::new()
        .route("/v1/images/edits", post(images_edits_handler))
        .layer(DefaultBodyLimit::disable());
    generate_router.merge(edit_router).with_state(gateway)
}

fn extract_api_key(headers: &HeaderMap) -> Option<String> {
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
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn images_generations_handler(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: OpenAiImageGenerateRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            return ImageGatewayError::invalid_request(
                None,
                format!("Invalid JSON request body: {err}"),
            )
            .into_openai_response();
        }
    };

    let raw_api_key = extract_api_key(&headers);
    let cancellation = CancellationToken::new();
    let mut guard = CancelOnDrop::new(cancellation.clone());

    let response = match gateway
        .image_generation()
        .execute_openai_generate(raw_api_key.as_deref(), request, cancellation)
        .await
    {
        Ok(payload) => (StatusCode::OK, axum::Json(payload)).into_response(),
        Err(err) => err.into_openai_response(),
    };
    guard.disarm();
    response
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonImageInput {
    Single(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct JsonImageEditBody {
    model: String,
    prompt: String,
    #[serde(default)]
    image: Option<JsonImageInput>,
    #[serde(default)]
    images: Option<Vec<JsonImageEntry>>,
    #[serde(default)]
    mask: Option<serde_json::Value>,
    #[serde(default)]
    n: Option<usize>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    response_format: Option<String>,
    #[serde(default)]
    output_format: Option<String>,
    #[serde(default)]
    aspect_ratio: Option<String>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonImageEntry {
    Raw(String),
    Object { image_url: String },
}

async fn images_edits_handler(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    let essence = content_type.split(';').next().unwrap_or_default().trim();

    let edit_request = if essence.eq_ignore_ascii_case("multipart/form-data") {
        let boundary = match parse_multipart_boundary(content_type) {
            Ok(b) => b,
            Err(err) => return err.into_openai_response(),
        };
        match parse_edit_multipart(&boundary, body).await {
            Ok(req) => req,
            Err(err) => return err.into_openai_response(),
        }
    } else if essence.eq_ignore_ascii_case("application/json") {
        match parse_edit_json(body).await {
            Ok(req) => req,
            Err(err) => return err.into_openai_response(),
        }
    } else {
        return ImageGatewayError::invalid_request(
            None,
            "Content-Type for /v1/images/edits must be multipart/form-data or application/json",
        )
        .into_openai_response();
    };

    let raw_api_key = extract_api_key(&headers);
    let cancellation = CancellationToken::new();
    let mut guard = CancelOnDrop::new(cancellation.clone());

    let response = match gateway
        .image_generation()
        .execute_openai_edit(raw_api_key.as_deref(), edit_request, cancellation)
        .await
    {
        Ok(payload) => (StatusCode::OK, axum::Json(payload)).into_response(),
        Err(err) => err.into_openai_response(),
    };
    guard.disarm();
    response
}

async fn parse_edit_json(body: Body) -> Result<OpenAiImageEditRequest, ImageGatewayError> {
    let bytes = axum::body::to_bytes(body, MAX_EDIT_JSON_BYTES)
        .await
        .map_err(|err| {
            ImageGatewayError::payload_too_large(
                None,
                format!("Failed to read JSON request body within limit: {err}"),
            )
        })?;
    let raw: JsonImageEditBody = serde_json::from_slice(&bytes).map_err(|err| {
        ImageGatewayError::invalid_request(None, format!("Invalid JSON request body: {err}"))
    })?;
    let mut references = Vec::new();
    if let Some(image) = raw.image {
        match image {
            JsonImageInput::Single(item) => {
                references.push(parse_json_reference_image(&item)?);
            }
            JsonImageInput::Many(items) => {
                if items.len() > MAX_CLIENT_REFERENCE_IMAGES {
                    return Err(ImageGatewayError::invalid_request(
                        Some("image"),
                        format!(
                            "Image generation accepts at most {MAX_CLIENT_REFERENCE_IMAGES} reference images"
                        ),
                    ));
                }
                for item in items {
                    references.push(parse_json_reference_image(&item)?);
                }
            }
        }
    }
    if let Some(images) = raw.images {
        if references.len() + images.len() > MAX_CLIENT_REFERENCE_IMAGES {
            return Err(ImageGatewayError::invalid_request(
                Some("images"),
                format!(
                    "Image generation accepts at most {MAX_CLIENT_REFERENCE_IMAGES} reference images"
                ),
            ));
        }
        for item in images {
            let value = match item {
                JsonImageEntry::Raw(s) => s,
                JsonImageEntry::Object { image_url } => image_url,
            };
            references.push(parse_json_reference_image(&value)?);
        }
    }

    Ok(OpenAiImageEditRequest {
        model: raw.model,
        prompt: raw.prompt,
        references,
        has_mask: raw.mask.is_some_and(|v| !v.is_null()),
        n: raw.n,
        size: raw.size,
        response_format: raw.response_format,
        output_format: raw.output_format,
        aspect_ratio: raw.aspect_ratio,
        resolution: raw.resolution,
        quality: raw.quality,
        user: raw.user,
    })
}

fn parse_multipart_boundary(content_type: &str) -> Result<String, ImageGatewayError> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("boundary")
        {
            let boundary = v.trim().trim_matches('"').trim();
            if !boundary.is_empty() && boundary.len() <= 200 {
                return Ok(boundary.to_owned());
            }
        }
    }
    Err(ImageGatewayError::invalid_request(
        None,
        "Missing multipart boundary in Content-Type header",
    ))
}

struct PartHeaders {
    name: Option<String>,
    content_type: Option<String>,
}

fn parse_part_headers(raw: &[u8]) -> Result<PartHeaders, ImageGatewayError> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        ImageGatewayError::invalid_request(None, "Multipart part headers are not valid UTF-8")
    })?;
    let mut name = None;
    let mut content_type = None;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if let Some((hdr_name, hdr_val)) = line.split_once(':') {
            let hdr_name = hdr_name.trim();
            let hdr_val = hdr_val.trim();
            if hdr_name.eq_ignore_ascii_case("content-disposition") {
                for seg in hdr_val.split(';').skip(1) {
                    if let Some((k, v)) = seg.trim().split_once('=')
                        && k.trim().eq_ignore_ascii_case("name")
                    {
                        name = Some(v.trim().trim_matches('"').to_owned());
                    }
                }
            } else if hdr_name.eq_ignore_ascii_case("content-type") {
                let mime = hdr_val.split(';').next().unwrap_or_default().trim();
                if !mime.is_empty() && !mime.eq_ignore_ascii_case("application/octet-stream") {
                    content_type = Some(mime.to_owned());
                }
            }
        }
    }
    Ok(PartHeaders { name, content_type })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    let crlf = find_subslice(buf, b"\r\n\r\n").map(|pos| (pos, 4));
    let lf = find_subslice(buf, b"\n\n").map(|pos| (pos, 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

async fn read_more_multipart(
    buf: &mut Vec<u8>,
    total: &mut u64,
    eof: &mut bool,
    stream: &mut axum::body::BodyDataStream,
) -> Result<bool, ImageGatewayError> {
    if *eof {
        return Ok(false);
    }
    match stream.next().await {
        Some(Ok(chunk)) => {
            *total = total.saturating_add(chunk.len() as u64);
            if *total > MAX_EDIT_MULTIPART_BYTES {
                return Err(ImageGatewayError::payload_too_large(
                    None,
                    "Multipart image edit request exceeds maximum allowed size",
                ));
            }
            buf.extend_from_slice(&chunk);
            Ok(true)
        }
        Some(Err(err)) => Err(ImageGatewayError::invalid_request(
            None,
            format!("Failed to read multipart request body: {err}"),
        )),
        None => {
            *eof = true;
            Ok(false)
        }
    }
}

async fn parse_edit_multipart(
    boundary: &str,
    body: Body,
) -> Result<OpenAiImageEditRequest, ImageGatewayError> {
    let mut data_stream = body.into_data_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut total_received: u64 = 0;
    let mut eof = false;

    let mut model = String::new();
    let mut prompt = String::new();
    let mut references: Vec<RawReferenceImage> = Vec::new();
    let mut has_mask = false;
    let mut n: Option<usize> = None;
    let mut size: Option<String> = None;
    let mut response_format: Option<String> = None;
    let mut output_format: Option<String> = None;
    let mut aspect_ratio: Option<String> = None;
    let mut resolution: Option<String> = None;
    let mut quality: Option<String> = None;
    let mut user: Option<String> = None;

    let first_marker = format!("--{boundary}").into_bytes();
    let crlf_marker = format!("\r\n--{boundary}").into_bytes();
    let lf_marker = format!("\n--{boundary}").into_bytes();

    // 1. Locate initial boundary `--<boundary>`
    loop {
        if let Some(pos) = find_subslice(&buf, &first_marker) {
            let after = pos + first_marker.len();
            if buf.len() >= after + 2 {
                if &buf[after..after + 2] == b"--" {
                    return Err(ImageGatewayError::invalid_request(
                        Some("image"),
                        "Multipart body contained no form fields",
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
            return Err(ImageGatewayError::invalid_request(
                None,
                "Could not locate initial multipart boundary",
            ));
        }
        if !read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream).await? {
            return Err(ImageGatewayError::invalid_request(
                None,
                "Unexpected EOF before initial multipart boundary",
            ));
        }
    }

    // 2. Parse parts
    'parts: loop {
        let headers = loop {
            if let Some((hdr_end, sep_len)) = find_header_end(&buf) {
                let raw_hdrs = buf[..hdr_end].to_vec();
                buf.drain(..hdr_end + sep_len);
                break parse_part_headers(&raw_hdrs)?;
            }
            if buf.len() > MAX_PART_HEADER_BYTES {
                return Err(ImageGatewayError::invalid_request(
                    None,
                    "Multipart part headers exceed maximum length",
                ));
            }
            if !read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream)
                .await?
            {
                return Err(ImageGatewayError::invalid_request(
                    None,
                    "Unexpected EOF while reading multipart part headers",
                ));
            }
        };

        let field_name = headers.name.as_deref().unwrap_or_default();
        let is_image_part = matches!(field_name, "image" | "image[]");
        let is_mask_part = field_name == "mask";

        if is_image_part && references.len() >= MAX_CLIENT_REFERENCE_IMAGES {
            return Err(ImageGatewayError::invalid_request(
                Some("image"),
                format!(
                    "Image generation accepts at most {MAX_CLIENT_REFERENCE_IMAGES} reference images"
                ),
            ));
        }

        let max_part_bytes = if is_image_part || is_mask_part {
            MAX_CLIENT_IMAGE_BYTES
        } else {
            MAX_TEXT_FIELD_BYTES
        };

        let mut part_bytes: Vec<u8> = Vec::new();
        let keep_margin = crlf_marker.len() + 2;

        loop {
            let found = find_subslice(&buf, &crlf_marker)
                .map(|p| (p, crlf_marker.len()))
                .or_else(|| find_subslice(&buf, &lf_marker).map(|p| (p, lf_marker.len())));

            if let Some((pos, marker_len)) = found {
                let after = pos + marker_len;
                while buf.len() < after + 2 {
                    if !read_more_multipart(
                        &mut buf,
                        &mut total_received,
                        &mut eof,
                        &mut data_stream,
                    )
                    .await?
                    {
                        break;
                    }
                }
                if part_bytes.len().saturating_add(pos) > max_part_bytes {
                    return Err(if is_image_part || is_mask_part {
                        ImageGatewayError::payload_too_large(
                            Some(if is_mask_part { "mask" } else { "image" }),
                            "Reference image exceeds the 32 MiB limit",
                        )
                    } else {
                        ImageGatewayError::invalid_request(
                            Some(field_name),
                            format!("Form field '{field_name}' exceeds maximum text length"),
                        )
                    });
                }
                if !is_mask_part {
                    part_bytes.extend_from_slice(&buf[..pos]);
                } else if pos > 0 || !part_bytes.is_empty() {
                    has_mask = true;
                }

                let is_final = buf.len() >= after + 2 && &buf[after..after + 2] == b"--";
                if is_final {
                    buf.drain(..after + 2);
                } else if buf.len() >= after + 2 && &buf[after..after + 2] == b"\r\n" {
                    buf.drain(..after + 2);
                } else if buf.len() >= after + 1 && buf[after] == b'\n' {
                    buf.drain(..after + 1);
                } else {
                    return Err(ImageGatewayError::invalid_request(
                        None,
                        "Malformed multipart boundary terminator",
                    ));
                }

                if is_image_part {
                    references.push(RawReferenceImage {
                        bytes: Bytes::from(part_bytes),
                        declared_mime: headers.content_type,
                    });
                } else if !is_mask_part {
                    let value = String::from_utf8(part_bytes).map_err(|_| {
                        ImageGatewayError::invalid_request(
                            Some(field_name),
                            format!("Form field '{field_name}' must be valid UTF-8"),
                        )
                    })?;
                    match field_name {
                        "model" => model = value,
                        "prompt" => prompt = value,
                        "n" => {
                            let trimmed = value.trim();
                            if !trimmed.is_empty() {
                                let parsed = trimmed.parse::<usize>().map_err(|_| {
                                    ImageGatewayError::invalid_request(
                                        Some("n"),
                                        "Parameter 'n' must be a positive integer",
                                    )
                                })?;
                                n = Some(parsed);
                            }
                        }
                        "size" => size = Some(value),
                        "response_format" => response_format = Some(value),
                        "output_format" => output_format = Some(value),
                        "aspect_ratio" => aspect_ratio = Some(value),
                        "resolution" => resolution = Some(value),
                        "quality" => quality = Some(value),
                        "user" => user = Some(value),
                        _ => {}
                    }
                }

                if is_final {
                    break 'parts;
                }
                break;
            }

            // Flush safe prefix to part_bytes so `buf` never grows unbounded.
            if buf.len() > keep_margin {
                let flush_len = buf.len() - keep_margin;
                if part_bytes.len().saturating_add(flush_len) > max_part_bytes {
                    return Err(if is_image_part || is_mask_part {
                        ImageGatewayError::payload_too_large(
                            Some(if is_mask_part { "mask" } else { "image" }),
                            "Reference image exceeds the 32 MiB limit",
                        )
                    } else {
                        ImageGatewayError::invalid_request(
                            Some(field_name),
                            format!("Form field '{field_name}' exceeds maximum text length"),
                        )
                    });
                }
                if !is_mask_part {
                    part_bytes.extend_from_slice(&buf[..flush_len]);
                } else if flush_len > 0 {
                    has_mask = true;
                }
                buf.drain(..flush_len);
            }

            if !read_more_multipart(&mut buf, &mut total_received, &mut eof, &mut data_stream)
                .await?
            {
                return Err(ImageGatewayError::invalid_request(
                    None,
                    "Unexpected EOF before closing multipart boundary",
                ));
            }
        }
    }

    Ok(OpenAiImageEditRequest {
        model,
        prompt,
        references,
        has_mask,
        n,
        size,
        response_format,
        output_format,
        aspect_ratio,
        resolution,
        quality,
        user,
    })
}
