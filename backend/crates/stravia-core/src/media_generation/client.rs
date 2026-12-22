//! Transport-agnostic client-facing image generation gateway service.
//!
//! Shared across:
//! - OpenAI Images API (`POST /v1/images/generations` and `POST /v1/images/edits`), and
//! - Google Gemini `POST /v1beta/models/{model}:generateContent` & `:streamGenerateContent`
//!   when the targeted Route has `RoutePurpose::ImageGeneration`.

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, STANDARD_NO_PAD as BASE64_STANDARD_NO_PAD,
    URL_SAFE as BASE64_URL_SAFE, URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD,
};
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stravia_runtime_contract::artifact::{ArtifactSettings, bytes_stream};
use stravia_runtime_contract::protocol::ir::{AiRequest, Usage};
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_vendor_sdk::{
    Capability, MediaArtifact, MediaImageAspectRatio, MediaImageBackground, MediaImageRequest,
    MediaImageResolution, MediaReference, OperationOutput,
};

use super::GenerationError;
use super::execution::{
    MAX_IMAGE_BYTES, check_execution, deadline_error, inspect_image_async, interruption,
    output_storage_error, publication_error, vendor_route_error,
};
use crate::Gateway;
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::error::{GatewayError, project_media_gateway_error};
use crate::interaction_observation::{
    AdmissionFacts, FailureDiagnostic, IngressObserver, IngressStart, RejectedOutcome, RunEvent,
    RunObserver, RunOutcome, RunStart,
};
use crate::plugin::{VendorCallContext, VendorRequest};
use crate::policy::PolicyRequestContext;
use crate::proxy::security::{ClientCredential, Security};
use crate::rpm::RootRequest;

pub const MAX_CLIENT_IMAGE_COUNT: usize = 10;
pub const MAX_CLIENT_IMAGE_BYTES: usize = MAX_IMAGE_BYTES;
const MAX_CONCURRENT_GENERATIONS: usize = 4;
const DEFAULT_IMAGE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageResponseFormat {
    B64Json,
    Url,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageOutputFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageOutputFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }

    fn image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Webp => ImageFormat::WebP,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawReferenceImage {
    pub bytes: Bytes,
    pub declared_mime: Option<String>,
}

/// OpenAI-compatible `POST /v1/images/generations` JSON request body.
#[derive(Debug, Clone, Deserialize)]
pub struct OpenAiImageGenerateRequest {
    pub model: String,
    pub prompt: String,
    #[serde(default)]
    pub n: Option<usize>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub response_format: Option<String>,
    #[serde(default)]
    pub output_format: Option<String>,
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
}

/// Normalized input for `POST /v1/images/edits` (from either multipart or JSON).
#[derive(Debug, Clone)]
pub struct OpenAiImageEditRequest {
    pub model: String,
    pub prompt: String,
    pub references: Vec<RawReferenceImage>,
    pub has_mask: bool,
    pub n: Option<usize>,
    pub size: Option<String>,
    pub response_format: Option<String>,
    pub output_format: Option<String>,
    pub aspect_ratio: Option<String>,
    pub resolution: Option<String>,
    pub background: Option<String>,
    pub quality: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImageGatewayError {
    pub status_code: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub param: Option<String>,
    pub message: String,
}

impl ImageGatewayError {
    pub fn invalid_request(param: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            error_type: "invalid_request_error",
            code: "invalid_request_error",
            param: param.map(str::to_owned),
            message: message.into(),
        }
    }

    pub fn unsupported_parameter(param: &str, message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            error_type: "invalid_request_error",
            code: "unsupported_parameter",
            param: Some(param.to_owned()),
            message: message.into(),
        }
    }

    pub fn payload_too_large(param: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            status_code: 413,
            error_type: "invalid_request_error",
            code: "payload_too_large",
            param: param.map(str::to_owned),
            message: message.into(),
        }
    }

    pub fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 401,
            error_type: "authentication_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 403,
            error_type: "permission_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 404,
            error_type: "invalid_request_error",
            code,
            param: Some("model".to_owned()),
            message: message.into(),
        }
    }

    pub fn rate_limited(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 429,
            error_type: "rate_limit_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 502,
            error_type: "server_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn service_unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 503,
            error_type: "server_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status_code: 500,
            error_type: "server_error",
            code: "internal_error",
            param: None,
            message: message.into(),
        }
    }

    pub fn from_gateway_error(error: GatewayError) -> Self {
        let projection = project_media_gateway_error(error);
        Self {
            status_code: projection.status_code,
            error_type: projection.error_type,
            code: projection.code,
            param: None,
            message: projection.message,
        }
    }

    fn from_generation_error(error: GenerationError) -> Self {
        match error.code {
            "cancelled" => Self {
                status_code: 499,
                error_type: "invalid_request_error",
                code: "cancelled",
                param: None,
                message: error.message,
            },
            "deadline_exceeded" => Self {
                status_code: 504,
                error_type: "server_error",
                code: "deadline_exceeded",
                param: None,
                message: error.message,
            },
            "unsupported_reference_image"
            | "invalid_reference_image"
            | "reference_image_limit_exceeded"
            | "invalid_generation_input" => Self {
                status_code: 400,
                error_type: "invalid_request_error",
                code: error.code,
                param: Some("image".to_owned()),
                message: error.message,
            },
            "transparent_background_unsupported" => Self {
                status_code: 400,
                error_type: "invalid_request_error",
                code: "unsupported_parameter",
                param: Some("background".to_owned()),
                message: error.message,
            },
            "artifact_download_unavailable"
            | "artifact_storage_failed"
            | "artifact_download_failed" => Self {
                status_code: 503,
                error_type: "server_error",
                code: error.code,
                param: None,
                message: error.message,
            },
            "invalid_generation_output" | "upstream_generation_failed" => {
                Self::bad_gateway(error.code, error.message)
            }
            _ => Self::internal(error.message),
        }
    }

    pub const fn gemini_status(&self) -> &'static str {
        match self.status_code {
            400 | 413 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            429 => "RESOURCE_EXHAUSTED",
            499 => "CANCELLED",
            503 => "UNAVAILABLE",
            504 => "DEADLINE_EXCEEDED",
            _ => "INTERNAL",
        }
    }

    pub fn into_openai_response(&self) -> Response {
        #[derive(Serialize)]
        struct Envelope<'a> {
            error: Detail<'a>,
        }
        #[derive(Serialize)]
        struct Detail<'a> {
            message: &'a str,
            #[serde(rename = "type")]
            error_type: &'a str,
            param: Option<&'a str>,
            code: &'a str,
        }
        let status =
            StatusCode::from_u16(self.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = Envelope {
            error: Detail {
                message: &self.message,
                error_type: self.error_type,
                param: self.param.as_deref(),
                code: self.code,
            },
        };
        (status, axum::Json(body)).into_response()
    }

    pub fn into_gemini_response(&self) -> Response {
        let status =
            StatusCode::from_u16(self.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = json!({
            "error": {
                "code": self.status_code,
                "message": self.message,
                "status": self.gemini_status(),
            }
        });
        (status, axum::Json(body)).into_response()
    }
}

struct OwnedRunFinalizer {
    observer: Option<RunObserver>,
    finished: bool,
}

impl OwnedRunFinalizer {
    fn new(observer: Option<RunObserver>) -> Self {
        Self {
            observer,
            finished: false,
        }
    }

    fn finish(&mut self, status: &str, client_output_committed: bool, reason: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(observer) = &self.observer {
            observer.finish(RunOutcome {
                client_output_committed,
                delivery: None,
                delivery_completed_at: if status == "completed" {
                    Some(chrono::Utc::now().timestamp_millis())
                } else {
                    None
                },
                status: status.to_owned(),
                terminal_reason: reason,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
    }
}

impl Drop for OwnedRunFinalizer {
    fn drop(&mut self) {
        self.finish("failed", false, Some("aborted".to_owned()));
    }
}

struct GeneratedImageItem {
    bytes: Bytes,
    mime_type: String,
    revised_prompt: Option<String>,
    download_url: Option<String>,
}

struct ClientImageResult {
    created: i64,
    model: String,
    images: Vec<GeneratedImageItem>,
    usage: Option<Usage>,
}

#[derive(Debug)]
struct ValidatedClientImageRequest {
    model: String,
    prompt: String,
    references: Vec<RawReferenceImage>,
    aspect_ratio: Option<MediaImageAspectRatio>,
    resolution: Option<MediaImageResolution>,
    background: Option<MediaImageBackground>,
    count: usize,
    response_format: ImageResponseFormat,
    output_format: Option<ImageOutputFormat>,
}

/// Parses OpenAI `size` (`"auto"` or `"<width>x<height>"`) into `(aspect_ratio, resolution)`.
pub fn parse_openai_size(
    raw: &str,
) -> Result<(Option<MediaImageAspectRatio>, Option<MediaImageResolution>), ImageGatewayError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return Ok((None, None));
    }
    let normalized = trimmed.to_ascii_lowercase();
    let Some((w_str, h_str)) = normalized.split_once('x') else {
        return Err(ImageGatewayError::invalid_request(
            Some("size"),
            format!("Invalid size '{trimmed}'; expected 'auto' or '<width>x<height>'"),
        ));
    };
    let width: u32 = w_str.parse().map_err(|_| {
        ImageGatewayError::invalid_request(
            Some("size"),
            format!("Invalid size '{trimmed}'; width must be a positive integer"),
        )
    })?;
    let height: u32 = h_str.parse().map_err(|_| {
        ImageGatewayError::invalid_request(
            Some("size"),
            format!("Invalid size '{trimmed}'; height must be a positive integer"),
        )
    })?;
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(ImageGatewayError::invalid_request(
            Some("size"),
            format!("Invalid size '{trimmed}'; dimensions must be between 1 and 16384"),
        ));
    }
    let aspect_ratio = if width == height {
        MediaImageAspectRatio::Square
    } else if width > height {
        // Midpoints between 4:3 (1.333), 3:2 (1.500), and 16:9 (1.778):
        // 17/12 (~1.417) and 59/36 (~1.639).
        if u64::from(width) * 12 <= u64::from(height) * 17 {
            MediaImageAspectRatio::Landscape
        } else if u64::from(width) * 36 <= u64::from(height) * 59 {
            MediaImageAspectRatio::Landscape3x2
        } else {
            MediaImageAspectRatio::Wide
        }
    } else if u64::from(height) * 12 <= u64::from(width) * 17 {
        MediaImageAspectRatio::Portrait
    } else if u64::from(height) * 36 <= u64::from(width) * 59 {
        MediaImageAspectRatio::Portrait2x3
    } else {
        MediaImageAspectRatio::Tall
    };
    let max_edge = width.max(height);
    let resolution = if max_edge <= 1792 {
        MediaImageResolution::OneK
    } else if max_edge <= 3072 {
        MediaImageResolution::TwoK
    } else {
        MediaImageResolution::FourK
    };
    Ok((Some(aspect_ratio), Some(resolution)))
}

pub fn parse_aspect_ratio(
    raw: &str,
    param: &str,
) -> Result<MediaImageAspectRatio, ImageGatewayError> {
    match raw.trim() {
        "1:1" => Ok(MediaImageAspectRatio::Square),
        "2:3" => Ok(MediaImageAspectRatio::Portrait2x3),
        "3:2" => Ok(MediaImageAspectRatio::Landscape3x2),
        "3:4" => Ok(MediaImageAspectRatio::Portrait),
        "4:3" => Ok(MediaImageAspectRatio::Landscape),
        "9:16" => Ok(MediaImageAspectRatio::Tall),
        "16:9" => Ok(MediaImageAspectRatio::Wide),
        other => Err(ImageGatewayError::unsupported_parameter(
            param,
            format!(
                "Unsupported aspect ratio '{other}'; supported values are 1:1, 2:3, 3:2, 3:4, 4:3, 9:16, 16:9"
            ),
        )),
    }
}

/// Parses OpenAI `background` (`"auto"`, `"opaque"`, `"transparent"`).
pub fn parse_background(
    raw: Option<&str>,
) -> Result<Option<MediaImageBackground>, ImageGatewayError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(value) if value.eq_ignore_ascii_case("auto") => Ok(Some(MediaImageBackground::Auto)),
        Some(value) if value.eq_ignore_ascii_case("opaque") => {
            Ok(Some(MediaImageBackground::Opaque))
        }
        Some(value) if value.eq_ignore_ascii_case("transparent") => {
            Ok(Some(MediaImageBackground::Transparent))
        }
        Some(other) => Err(ImageGatewayError::unsupported_parameter(
            "background",
            format!(
                "Unsupported background '{other}'; supported values are auto, opaque, transparent"
            ),
        )),
    }
}

pub fn parse_resolution(raw: &str, param: &str) -> Result<MediaImageResolution, ImageGatewayError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "1K" => Ok(MediaImageResolution::OneK),
        "2K" => Ok(MediaImageResolution::TwoK),
        "4K" => Ok(MediaImageResolution::FourK),
        _ => Err(ImageGatewayError::unsupported_parameter(
            param,
            format!(
                "Unsupported resolution '{}'; supported values are 1K, 2K, 4K",
                raw.trim()
            ),
        )),
    }
}

pub fn parse_response_format(raw: Option<&str>) -> Result<ImageResponseFormat, ImageGatewayError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("b64_json") => Ok(ImageResponseFormat::B64Json),
        Some("url") => Ok(ImageResponseFormat::Url),
        Some(other) => Err(ImageGatewayError::unsupported_parameter(
            "response_format",
            format!("Unsupported response_format '{other}'; supported values are b64_json, url"),
        )),
    }
}

pub fn parse_output_format(
    raw: Option<&str>,
) -> Result<Option<ImageOutputFormat>, ImageGatewayError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(value) if value.eq_ignore_ascii_case("png") => Ok(Some(ImageOutputFormat::Png)),
        Some(value) if value.eq_ignore_ascii_case("jpeg") || value.eq_ignore_ascii_case("jpg") => {
            Ok(Some(ImageOutputFormat::Jpeg))
        }
        Some(value) if value.eq_ignore_ascii_case("webp") => Ok(Some(ImageOutputFormat::Webp)),
        Some(other) => Err(ImageGatewayError::unsupported_parameter(
            "output_format",
            format!("Unsupported output_format '{other}'; supported values are png, jpeg, webp"),
        )),
    }
}

/// Decodes a data URI (`data:image/png;base64,...`) or raw base64 string into a reference image.
pub fn parse_json_reference_image(raw: &str) -> Result<RawReferenceImage, ImageGatewayError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("image"),
            "Reference image data must not be empty",
        ));
    }
    let (declared_mime, encoded) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, payload)) = rest.split_once(',') else {
            return Err(ImageGatewayError::invalid_request(
                Some("image"),
                "Invalid data URI for reference image",
            ));
        };
        let meta = meta.trim();
        let Some(mime_part) = meta.strip_suffix(";base64") else {
            return Err(ImageGatewayError::invalid_request(
                Some("image"),
                "Reference image data URI must use base64 encoding",
            ));
        };
        let mime = mime_part.trim();
        ((!mime.is_empty()).then(|| mime.to_owned()), payload.trim())
    } else {
        (None, trimmed)
    };
    decode_base64_reference(encoded, declared_mime, "image")
}

fn decode_base64_reference(
    encoded: &str,
    declared_mime: Option<String>,
    param: &str,
) -> Result<RawReferenceImage, ImageGatewayError> {
    let compact: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some(param),
            "Reference image base64 payload must not be empty",
        ));
    }
    let max_encoded = MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4;
    if compact.len() > max_encoded {
        return Err(ImageGatewayError::payload_too_large(
            Some(param),
            "Reference image exceeds the 32 MiB limit",
        ));
    }
    // Accept RFC 4648 standard (+/) and URL-safe (-_) base64, padded or unpadded,
    // matching Google Protobuf JSON `bytes` encoding (e.g. `google-genai` Python SDK v3+).
    let is_url_safe = compact.contains('-') || compact.contains('_');
    let decoded = if is_url_safe {
        BASE64_URL_SAFE
            .decode(&compact)
            .or_else(|_| BASE64_URL_SAFE_NO_PAD.decode(compact.trim_end_matches('=')))
    } else {
        BASE64_STANDARD
            .decode(&compact)
            .or_else(|_| BASE64_STANDARD_NO_PAD.decode(compact.trim_end_matches('=')))
    }
    .map_err(|_| {
        ImageGatewayError::invalid_request(
            Some(param),
            "Reference image contains invalid base64 data",
        )
    })?;
    if decoded.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some(param),
            "Reference image must not be empty",
        ));
    }
    if decoded.len() > MAX_IMAGE_BYTES {
        return Err(ImageGatewayError::payload_too_large(
            Some(param),
            "Reference image exceeds the 32 MiB limit",
        ));
    }
    Ok(RawReferenceImage {
        bytes: Bytes::from(decoded),
        declared_mime,
    })
}

fn validate_count(n: Option<usize>, param: &str) -> Result<usize, ImageGatewayError> {
    let count = n.unwrap_or(1);
    if count == 0 || count > MAX_CLIENT_IMAGE_COUNT {
        return Err(ImageGatewayError::invalid_request(
            Some(param),
            format!("'{param}' must be between 1 and {MAX_CLIENT_IMAGE_COUNT}"),
        ));
    }
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn validate_openai_fields(
    model: String,
    prompt: String,
    references: Vec<RawReferenceImage>,
    has_mask: bool,
    n: Option<usize>,
    size: Option<String>,
    response_format: Option<String>,
    output_format: Option<String>,
    aspect_ratio: Option<String>,
    resolution: Option<String>,
    background: Option<String>,
) -> Result<ValidatedClientImageRequest, ImageGatewayError> {
    if has_mask {
        return Err(ImageGatewayError::unsupported_parameter(
            "mask",
            "Image mask inpainting is not supported by Stravia image generation routes",
        ));
    }
    let model = model.trim().to_owned();
    if model.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("model"),
            "model is required",
        ));
    }
    if prompt.trim().is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("prompt"),
            "prompt must not be empty",
        ));
    }
    let count = validate_count(n, "n")?;
    let (size_ratio, size_res) = match size.as_deref() {
        Some(raw) => parse_openai_size(raw)?,
        None => (None, None),
    };
    let explicit_ratio = match aspect_ratio
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_aspect_ratio(raw, "aspect_ratio")?),
        None => None,
    };
    let explicit_res = match resolution
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_resolution(raw, "resolution")?),
        None => None,
    };
    let response_format = parse_response_format(response_format.as_deref())?;
    let output_format = parse_output_format(output_format.as_deref())?;
    let background = parse_background(background.as_deref())?;
    if background == Some(MediaImageBackground::Transparent)
        && output_format == Some(ImageOutputFormat::Jpeg)
    {
        return Err(ImageGatewayError::invalid_request(
            Some("output_format"),
            "Transparent background is not supported with output_format 'jpeg'; use 'png' or 'webp'",
        ));
    }

    Ok(ValidatedClientImageRequest {
        model,
        prompt,
        references,
        aspect_ratio: explicit_ratio.or(size_ratio),
        resolution: explicit_res.or(size_res),
        background,
        count,
        response_format,
        output_format,
    })
}

fn parse_gemini_image_request(
    model: &str,
    body: &Value,
) -> Result<ValidatedClientImageRequest, ImageGatewayError> {
    let model = model.trim().to_owned();
    if model.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("model"),
            "model is required",
        ));
    }
    let obj = body.as_object().ok_or_else(|| {
        ImageGatewayError::invalid_request(None, "Request body must be a JSON object")
    })?;
    let contents = obj
        .get("contents")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ImageGatewayError::invalid_request(
                Some("contents"),
                "contents must be a non-empty array",
            )
        })?;
    if contents.is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("contents"),
            "contents must not be empty",
        ));
    }

    let mut prompt_segments: Vec<String> = Vec::new();
    let mut references: Vec<RawReferenceImage> = Vec::new();

    for content in contents {
        let Some(parts) = content.get("parts").and_then(Value::as_array) else {
            return Err(ImageGatewayError::invalid_request(
                Some("contents"),
                "Each content item must contain a parts array",
            ));
        };
        for part in parts {
            let Some(part_obj) = part.as_object() else {
                return Err(ImageGatewayError::invalid_request(
                    Some("contents"),
                    "Each part must be a JSON object",
                ));
            };
            if let Some(text) = part_obj.get("text").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    prompt_segments.push(trimmed.to_owned());
                }
            }
            if part_obj.contains_key("fileData") || part_obj.contains_key("file_data") {
                return Err(ImageGatewayError::unsupported_parameter(
                    "contents.parts.fileData",
                    "fileData is not supported for image generation; pass reference images via inlineData",
                ));
            }
            if let Some(inline) = part_obj
                .get("inlineData")
                .or_else(|| part_obj.get("inline_data"))
            {
                let Some(inline_obj) = inline.as_object() else {
                    return Err(ImageGatewayError::invalid_request(
                        Some("contents.parts.inlineData"),
                        "inlineData must be a JSON object",
                    ));
                };
                let data = inline_obj
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ImageGatewayError::invalid_request(
                            Some("contents.parts.inlineData.data"),
                            "inlineData.data must be a base64 string",
                        )
                    })?;
                let declared_mime = inline_obj
                    .get("mimeType")
                    .or_else(|| inline_obj.get("mime_type"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                references.push(decode_base64_reference(
                    data,
                    declared_mime,
                    "contents.parts.inlineData",
                )?);
            }
        }
    }

    let prompt = prompt_segments.join("\n");
    if prompt.trim().is_empty() {
        return Err(ImageGatewayError::invalid_request(
            Some("contents"),
            "contents must include at least one non-empty text part for the image prompt",
        ));
    }

    let mut aspect_ratio = None;
    let mut resolution = None;
    let mut count = 1usize;

    if let Some(gen_cfg) = obj
        .get("generationConfig")
        .or_else(|| obj.get("generation_config"))
        .and_then(Value::as_object)
    {
        if let Some(modalities) = gen_cfg
            .get("responseModalities")
            .or_else(|| gen_cfg.get("response_modalities"))
            .and_then(Value::as_array)
            && !modalities.is_empty()
            && !modalities.iter().any(|item| {
                item.as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("IMAGE"))
            })
        {
            return Err(ImageGatewayError::unsupported_parameter(
                "generationConfig.responseModalities",
                "Image generation routes require IMAGE in responseModalities when specified",
            ));
        }

        if let Some(raw_count) = gen_cfg
            .get("candidateCount")
            .or_else(|| gen_cfg.get("candidate_count"))
        {
            let parsed = raw_count.as_u64().and_then(|v| usize::try_from(v).ok());
            match parsed {
                Some(v) => count = validate_count(Some(v), "generationConfig.candidateCount")?,
                None => {
                    return Err(ImageGatewayError::invalid_request(
                        Some("generationConfig.candidateCount"),
                        format!(
                            "candidateCount must be an integer between 1 and {MAX_CLIENT_IMAGE_COUNT}"
                        ),
                    ));
                }
            }
        }

        if let Some(img_cfg) = gen_cfg
            .get("imageConfig")
            .or_else(|| gen_cfg.get("image_config"))
            .and_then(Value::as_object)
        {
            if let Some(raw_ratio) = img_cfg
                .get("aspectRatio")
                .or_else(|| img_cfg.get("aspect_ratio"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                aspect_ratio = Some(parse_aspect_ratio(
                    raw_ratio,
                    "generationConfig.imageConfig.aspectRatio",
                )?);
            }
            if let Some(raw_size) = img_cfg
                .get("imageSize")
                .or_else(|| img_cfg.get("image_size"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                resolution = Some(parse_resolution(
                    raw_size,
                    "generationConfig.imageConfig.imageSize",
                )?);
            }
        }
    }

    Ok(ValidatedClientImageRequest {
        model,
        prompt,
        references,
        aspect_ratio,
        resolution,
        background: None,
        count,
        response_format: ImageResponseFormat::B64Json,
        output_format: None,
    })
}

fn merge_usage(acc: &mut Option<Usage>, next: Option<Usage>) {
    let Some(next) = next else { return };
    match acc {
        None => *acc = Some(next),
        Some(total) => {
            total.prompt_tokens = total.prompt_tokens.saturating_add(next.prompt_tokens);
            total.completion_tokens = total
                .completion_tokens
                .saturating_add(next.completion_tokens);
            total.total_tokens = total.total_tokens.saturating_add(next.total_tokens);
            total.required_components_known &= next.required_components_known;
            total.cache_read_tokens = match (total.cache_read_tokens, next.cache_read_tokens) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            total.reasoning_tokens = match (total.reasoning_tokens, next.reasoning_tokens) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            total.cache_creation_tokens =
                match (total.cache_creation_tokens, next.cache_creation_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
        }
    }
}

async fn transcode_image_if_needed(
    bytes: Bytes,
    actual_mime: &'static str,
    target: Option<ImageOutputFormat>,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> Result<(Bytes, String), ImageGatewayError> {
    let Some(target) = target else {
        return Ok((bytes, actual_mime.to_owned()));
    };
    if target.mime_type() == actual_mime {
        return Ok((bytes, actual_mime.to_owned()));
    }
    let worker_cancel = cancellation.clone();
    let mut task = tokio::task::spawn_blocking(move || -> Result<Bytes, ImageGatewayError> {
        check_execution(&worker_cancel, deadline)
            .map_err(ImageGatewayError::from_generation_error)?;
        let decoded = ImageReader::new(Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|_| {
                ImageGatewayError::bad_gateway(
                    "invalid_generation_output",
                    "Generated image could not be decoded for format conversion",
                )
            })?
            .decode()
            .map_err(|_| {
                ImageGatewayError::bad_gateway(
                    "invalid_generation_output",
                    "Generated image could not be decoded for format conversion",
                )
            })?;
        let mut out = Cursor::new(Vec::new());
        match target {
            ImageOutputFormat::Jpeg => {
                decoded
                    .to_rgb8()
                    .write_to(&mut out, target.image_format())
                    .map_err(|_| ImageGatewayError::internal("Failed to encode image as JPEG"))?;
            }
            ImageOutputFormat::Png | ImageOutputFormat::Webp => {
                decoded
                    .write_to(&mut out, target.image_format())
                    .map_err(|_| {
                        ImageGatewayError::internal(format!(
                            "Failed to encode image as {}",
                            target.as_str()
                        ))
                    })?;
            }
        }
        check_execution(&worker_cancel, deadline)
            .map_err(ImageGatewayError::from_generation_error)?;
        Ok(Bytes::from(out.into_inner()))
    });

    let converted = tokio::select! {
        biased;
        res = &mut task => res.map_err(|_| ImageGatewayError::internal("Image conversion task failed"))??,
        _ = cancellation.cancelled() => {
            if let Err(error) = task.await {
                tracing::debug!(%error, "Image conversion failed after cancellation");
            }
            return Err(ImageGatewayError::from_generation_error(interruption(deadline)));
        }
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            if let Err(error) = task.await {
                tracing::debug!(%error, "Image conversion failed after deadline");
            }
            return Err(ImageGatewayError::from_generation_error(deadline_error()));
        }
    };
    Ok((converted, target.mime_type().to_owned()))
}

fn encode_openai_response(result: &ClientImageResult, format: ImageResponseFormat) -> Value {
    let data: Vec<Value> = result
        .images
        .iter()
        .map(|item| {
            let mut entry = match format {
                ImageResponseFormat::B64Json => json!({
                    "b64_json": BASE64_STANDARD.encode(&item.bytes),
                }),
                ImageResponseFormat::Url => json!({
                    "url": item.download_url.as_deref().unwrap_or_default(),
                }),
            };
            if let Some(revised) = item
                .revised_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry["revised_prompt"] = Value::String(revised.to_owned());
            }
            entry
        })
        .collect();

    let mut payload = json!({
        "created": result.created,
        "data": data,
    });
    if let Some(first) = result.images.first() {
        let output_format = match first.mime_type.as_str() {
            "image/jpeg" => Some("jpeg"),
            "image/webp" => Some("webp"),
            "image/png" => Some("png"),
            _ => None,
        };
        if let Some(fmt) = output_format {
            payload["output_format"] = Value::String(fmt.to_owned());
        }
    }
    if let Some(usage) = &result.usage {
        payload["usage"] = json!({
            "input_tokens": usage.prompt_tokens,
            "output_tokens": usage.completion_tokens,
            "total_tokens": usage.total_tokens,
        });
    }
    payload
}

fn encode_gemini_response(result: &ClientImageResult) -> Value {
    let candidates: Vec<Value> = result
        .images
        .iter()
        .enumerate()
        .map(|(index, item)| {
            json!({
                "content": {
                    "role": "model",
                    "parts": [{
                        "inlineData": {
                            "mimeType": item.mime_type,
                            "data": BASE64_STANDARD.encode(&item.bytes),
                        }
                    }]
                },
                "finishReason": "STOP",
                "index": index,
            })
        })
        .collect();

    let mut payload = json!({
        "candidates": candidates,
        "modelVersion": result.model,
    });
    if let Some(usage) = &result.usage {
        let mut usage_meta = json!({
            "promptTokenCount": usage.prompt_tokens,
            "candidatesTokenCount": usage.completion_tokens,
            "totalTokenCount": usage.total_tokens,
        });
        if let Some(cached) = usage.cache_read_tokens {
            usage_meta["cachedContentTokenCount"] = json!(cached);
        }
        payload["usageMetadata"] = usage_meta;
    }
    payload
}

/// Core reusable client-facing image generation gateway service.
#[derive(Clone)]
pub struct ImageGenerationService {
    gateway: Gateway,
}

impl ImageGenerationService {
    pub fn new(gateway: Gateway) -> Self {
        Self { gateway }
    }

    /// Executes OpenAI `POST /v1/images/generations`.
    pub async fn execute_openai_generate(
        &self,
        raw_api_key: Option<&str>,
        request: OpenAiImageGenerateRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, ImageGatewayError> {
        let request_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::REQ,
        );
        let ingress_observer = self.gateway.observation.observe_ingress(IngressStart {
            id: request_id.clone(),
            method: "POST".to_owned(),
            path: "/v1/images/generations".to_owned(),
            protocol: "openai_images_generations_v1".to_owned(),
        });
        let validated = match validate_openai_fields(
            request.model,
            request.prompt,
            Vec::new(),
            false,
            request.n,
            request.size,
            request.response_format,
            request.output_format,
            request.aspect_ratio,
            request.resolution,
            request.background,
        ) {
            Ok(v) => v,
            Err(err) => {
                reject_ingress(ingress_observer, "validation", &err);
                return Err(err);
            }
        };
        let response_format = validated.response_format;
        let credential = ClientCredential::from_secret(raw_api_key.map(str::to_owned));
        let result = self
            .execute_validated(
                request_id,
                ingress_observer,
                "openai_images_generations_v1",
                credential,
                validated,
                cancellation,
            )
            .await?;
        Ok(encode_openai_response(&result, response_format))
    }

    /// Executes OpenAI `POST /v1/images/edits`.
    pub async fn execute_openai_edit(
        &self,
        raw_api_key: Option<&str>,
        request: OpenAiImageEditRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, ImageGatewayError> {
        let request_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::REQ,
        );
        let ingress_observer = self.gateway.observation.observe_ingress(IngressStart {
            id: request_id.clone(),
            method: "POST".to_owned(),
            path: "/v1/images/edits".to_owned(),
            protocol: "openai_images_edits_v1".to_owned(),
        });
        if request.references.is_empty() && !request.has_mask {
            let err = ImageGatewayError::invalid_request(
                Some("image"),
                "At least one reference image is required for /v1/images/edits",
            );
            reject_ingress(ingress_observer, "validation", &err);
            return Err(err);
        }
        let validated = match validate_openai_fields(
            request.model,
            request.prompt,
            request.references,
            request.has_mask,
            request.n,
            request.size,
            request.response_format,
            request.output_format,
            request.aspect_ratio,
            request.resolution,
            request.background,
        ) {
            Ok(v) => v,
            Err(err) => {
                reject_ingress(ingress_observer, "validation", &err);
                return Err(err);
            }
        };
        let response_format = validated.response_format;
        let credential = ClientCredential::from_secret(raw_api_key.map(str::to_owned));
        let result = self
            .execute_validated(
                request_id,
                ingress_observer,
                "openai_images_edits_v1",
                credential,
                validated,
                cancellation,
            )
            .await?;
        Ok(encode_openai_response(&result, response_format))
    }

    /// Executes Gemini `POST /v1beta/models/{model}:generateContent` or `:streamGenerateContent`
    /// when `{model}` resolves to an enabled `RoutePurpose::ImageGeneration` Route.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_gemini_http(
        &self,
        request_id: String,
        ingress_observer: IngressObserver,
        auth_headers: &HeaderMap,
        model: &str,
        is_stream: bool,
        body: Value,
        cancellation: CancellationToken,
    ) -> Response {
        let validated = match parse_gemini_image_request(model, &body) {
            Ok(v) => v,
            Err(err) => {
                reject_ingress(ingress_observer, "validation", &err);
                return err.into_gemini_response();
            }
        };
        let credential = ClientCredential::from_inference_headers(auth_headers);
        let result = match self
            .execute_validated(
                request_id,
                ingress_observer,
                "google_gemini_image_v1beta",
                credential,
                validated,
                cancellation,
            )
            .await
        {
            Ok(res) => res,
            Err(err) => return err.into_gemini_response(),
        };
        let payload = encode_gemini_response(&result);
        if is_stream {
            let Ok(serialized) = serde_json::to_string(&payload) else {
                return ImageGatewayError::internal("Failed to serialize Gemini SSE response")
                    .into_gemini_response();
            };
            let sse = format!("data: {serialized}\n\n");
            Response::builder()
                .status(StatusCode::OK)
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                )
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
                .header("x-accel-buffering", HeaderValue::from_static("no"))
                .body(axum::body::Body::from(sse))
                .expect("Gemini image SSE response should be valid")
        } else {
            (StatusCode::OK, axum::Json(payload)).into_response()
        }
    }

    async fn execute_validated(
        &self,
        request_id: String,
        mut ingress_observer: IngressObserver,
        ingress_protocol: &'static str,
        credential: ClientCredential,
        validated: ValidatedClientImageRequest,
        cancellation: CancellationToken,
    ) -> Result<ClientImageResult, ImageGatewayError> {
        ingress_observer.set_model(&validated.model);

        // 1. Authenticate Principal via Security.
        let security = Security::new(self.gateway.storage.auth());
        let authenticated = match security.authenticated_principal(&credential).await {
            Ok(auth) => auth,
            Err(err) => {
                let image_err = ImageGatewayError::from_gateway_error(err);
                reject_ingress(ingress_observer, "auth", &image_err);
                return Err(image_err);
            }
        };
        let principal = authenticated.principal.clone();
        let key_id = principal.api_key_id().expect("authenticated API key");
        ingress_observer.set_authenticated_source(key_id, &authenticated.api_key_name);
        ingress_observer
            .set_authenticated_project(&authenticated.project_id, &authenticated.project_name);

        // 2. Execution policy check (`PolicyResolver`).
        let policy_ctx =
            PolicyRequestContext::inference(key_id, &authenticated.project_id, &validated.model);
        let execution_policy = match self.gateway.policy_resolver.resolve(&policy_ctx).await {
            Ok(policy) => {
                if !policy.allows_route(&validated.model) {
                    let err = ImageGatewayError::forbidden(
                        "policy_route_denied",
                        "Requested route is denied by execution policy",
                    );
                    reject_ingress(ingress_observer, "policy", &err);
                    return Err(err);
                }
                policy
            }
            Err(denial) => {
                let err = ImageGatewayError {
                    status_code: denial.status_code().as_u16(),
                    error_type: "permission_error",
                    code: "policy_denied",
                    param: None,
                    message: denial.message,
                };
                ingress_observer.reject_pending(RejectedOutcome {
                    stage: "policy".to_owned(),
                    code: denial.code,
                    status_code: err.status_code,
                    failure: None,
                });
                return Err(err);
            }
        };

        // 3. SpendLimit pre-check & Dual-Layer Root RPM admission.
        let rpm_limit = execution_policy.tighten_rpm_limit(authenticated.rpm_limit);
        let spend_limit_nanos =
            execution_policy.tighten_spend_limit(authenticated.spend_limit_nanos);

        if let Err(err) = self
            .gateway
            .check_spend_limits(
                authenticated.owner_user_id.as_deref(),
                &authenticated.project_id,
                authenticated.project_spend_limit_nanos,
                key_id,
                spend_limit_nanos,
            )
            .await
        {
            let code = match &err {
                GatewayError::ProjectSpendLimitReached => "project_spend_limit",
                GatewayError::UserSpendLimitReached => "user_spend_limit",
                _ => "spend_limit",
            };
            let image_err = ImageGatewayError::from_gateway_error(err);
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "admission".to_owned(),
                code: code.to_owned(),
                status_code: image_err.status_code,
                failure: None,
            });
            return Err(image_err);
        }
        if let Err(err) = self.gateway.acquire_root_rpm(
            authenticated.owner_user_id.as_deref(),
            authenticated.user_rpm_limit,
            &authenticated.project_id,
            authenticated.project_rpm_limit,
            &principal,
            rpm_limit,
        ) {
            let code = match &err {
                GatewayError::ProjectRpmExceeded { .. } => "project_rpm_limit",
                GatewayError::UserRpmExceeded { .. } => "user_rpm_limit",
                _ => "rpm_limit",
            };
            let image_err = ImageGatewayError::from_gateway_error(err);
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "admission".to_owned(),
                code: code.to_owned(),
                status_code: image_err.status_code,
                failure: None,
            });
            return Err(image_err);
        }

        // 4. Route lookup, authorization, RoutePurpose::ImageGeneration & capability check.
        let route = {
            let guard = self.gateway.model_cache.read().await;
            guard
                .models
                .iter()
                .find(|r| r.model_id == validated.model && r.is_enabled)
                .cloned()
        };
        let Some(route) = route else {
            let err = ImageGatewayError::not_found(
                "model_not_found",
                format!("Model '{}' not found", validated.model),
            );
            reject_ingress(ingress_observer, "routing", &err);
            return Err(err);
        };
        if let Err(err) = security.authorize_principal_model(&principal, &route).await {
            let image_err = ImageGatewayError::from_gateway_error(err);
            reject_ingress(ingress_observer, "auth", &image_err);
            return Err(image_err);
        }
        if route.purpose != Some(RoutePurpose::ImageGeneration) {
            let actual = route.purpose.map(|p| p.as_str()).unwrap_or("unspecified");
            let err = ImageGatewayError::invalid_request(
                Some("model"),
                format!(
                    "Route '{}' has purpose '{actual}', expected 'image_generation'",
                    route.model_id
                ),
            );
            reject_ingress(ingress_observer, "validation", &err);
            return Err(err);
        }
        if let Err(err) = self
            .gateway
            .validate_vendor_route_capability(&route, Capability::MediaImage)
            .await
        {
            let image_err = ImageGatewayError::service_unavailable(
                "image_generation_target_incompatible",
                format!(
                    "Route '{}' has no compatible image target: {err}",
                    route.model_id
                ),
            );
            reject_ingress(ingress_observer, "routing", &image_err);
            return Err(image_err);
        }

        let deadline = Instant::now() + DEFAULT_IMAGE_TIMEOUT;
        if let Err(error) = self
            .gateway
            .validate_vendor_image_request(
                &route,
                validated.references.len(),
                validated.background == Some(MediaImageBackground::Transparent),
            )
            .await
        {
            let err = ImageGatewayError::from_generation_error(vendor_route_error(
                error.into(),
                &cancellation,
                deadline,
                None,
            ));
            reject_ingress(ingress_observer, "routing", &err);
            return Err(err);
        }

        // 5. Fail-fast URL download settings check before burning upstream quota.
        let download_settings = if validated.response_format == ImageResponseFormat::Url {
            if self.gateway.artifact_store().is_none() {
                let err = ImageGatewayError::service_unavailable(
                    "artifact_storage_failed",
                    "Artifact storage is unavailable for response_format 'url'",
                );
                reject_ingress(ingress_observer, "validation", &err);
                return Err(err);
            }
            let settings = crate::media::ingest::settings(&self.gateway)
                .await
                .map_err(|error| {
                    ImageGatewayError::service_unavailable(
                        "artifact_download_unavailable",
                        error.to_string(),
                    )
                });
            let settings = match settings {
                Ok(s) => s,
                Err(err) => {
                    reject_ingress(ingress_observer, "validation", &err);
                    return Err(err);
                }
            };
            if let Err(error) = settings.validate_for_save() {
                let err = ImageGatewayError::service_unavailable(
                    "artifact_download_unavailable",
                    format!(
                        "response_format 'url' requires valid client_base_url artifact settings: {error}"
                    ),
                );
                reject_ingress(ingress_observer, "validation", &err);
                return Err(err);
            }
            Some(Arc::new(settings))
        } else {
            None
        };

        // 6. Validate and decode all reference images before starting upstream calls.
        let mut materialized_references = Vec::with_capacity(validated.references.len());
        for raw in validated.references {
            if raw.bytes.is_empty() || raw.bytes.len() > MAX_IMAGE_BYTES {
                let err = ImageGatewayError::payload_too_large(
                    Some("image"),
                    "Reference image must be non-empty and at most 32 MiB",
                );
                reject_ingress(ingress_observer, "validation", &err);
                return Err(err);
            }
            let (media_type, _, _) = match inspect_image_async(
                raw.bytes.clone(),
                raw.declared_mime,
                "reference image",
                &cancellation,
                deadline,
            )
            .await
            {
                Ok(info) => info,
                Err(err) => {
                    let image_err = ImageGatewayError::from_generation_error(err);
                    reject_ingress(ingress_observer, "validation", &image_err);
                    return Err(image_err);
                }
            };
            materialized_references.push(MediaReference {
                media_type: media_type.to_owned(),
                bytes: raw.bytes.to_vec(),
            });
        }

        if let Err(error) = self.gateway.instance_window.admit_http().await {
            let err = if error.status() == 429 {
                ImageGatewayError::rate_limited(error.code(), error.to_string())
            } else {
                ImageGatewayError::service_unavailable(error.code(), error.to_string())
            };
            reject_ingress(ingress_observer, "admission", &err);
            return Err(err);
        }

        // 7. Admit lightweight single-shot RunObserver (no GenerationChain / InferenceRun).
        let run_observer = ingress_observer.admit(
            RunStart {
                id: request_id,
                principal: key_id.to_owned(),
                api_key_id: Some(key_id.to_owned()),
                api_key_name: Some(authenticated.api_key_name),
                route_id: route.id.to_string(),
                model_display_name: route.display_name.clone(),
                ingress_protocol: ingress_protocol.to_owned(),
            },
            AdmissionFacts {
                client_request: Arc::new(AiRequest::new(route.id.to_string(), Vec::new())),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        );
        let mut run_finalizer = OwnedRunFinalizer::new(Some(run_observer.clone()));
        let root_request = RootRequest::default();

        let media_request = MediaImageRequest {
            prompt: validated.prompt,
            references: materialized_references,
            aspect_ratio: validated.aspect_ratio,
            resolution: validated.resolution,
            background: validated.background,
        };

        let execution_result = self
            .execute_batch(
                &principal,
                &route,
                media_request,
                validated.count,
                validated.output_format,
                download_settings,
                &run_observer,
                &root_request,
                cancellation,
                deadline,
            )
            .await;

        match execution_result {
            Ok((images, usage)) => {
                run_observer.record(RunEvent::ClientOutputCommitted);
                run_finalizer.finish("completed", true, None);
                Ok(ClientImageResult {
                    created: chrono::Utc::now().timestamp(),
                    model: route.model_id.to_string(),
                    images,
                    usage,
                })
            }
            Err(err) => {
                let status = if err.code == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                };
                run_finalizer.finish(status, false, Some(err.code.to_owned()));
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_batch(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        request: MediaImageRequest,
        count: usize,
        output_format: Option<ImageOutputFormat>,
        download_settings: Option<Arc<ArtifactSettings>>,
        observer: &RunObserver,
        root_request: &RootRequest,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<(Vec<GeneratedImageItem>, Option<Usage>), ImageGatewayError> {
        if count == 1 {
            let (item, usage) = self
                .generate_one(
                    principal,
                    route,
                    request,
                    output_format,
                    download_settings,
                    observer,
                    root_request,
                    cancellation,
                    deadline,
                )
                .await?;
            return Ok((vec![item], usage));
        }

        // Bounded concurrency for n > 1: preserves ordering and cancels sibling
        // calls immediately on first failure or client disconnect.
        let batch_cancel = cancellation.child_token();
        let concurrency = count.min(MAX_CONCURRENT_GENERATIONS);
        let mut futures_stream = stream::iter(0..count)
            .map(|_| {
                let service = self.clone();
                let principal = principal.clone();
                let route = route.clone();
                let req = request.clone();
                let download_settings = download_settings.clone();
                let observer = observer.clone();
                let root_request = root_request.clone();
                let slot_cancel = batch_cancel.clone();
                async move {
                    service
                        .generate_one(
                            &principal,
                            &route,
                            req,
                            output_format,
                            download_settings,
                            &observer,
                            &root_request,
                            slot_cancel,
                            deadline,
                        )
                        .await
                }
            })
            .buffered(concurrency);

        let mut images = Vec::with_capacity(count);
        let mut total_usage = None;
        while let Some(result) = futures_stream.next().await {
            match result {
                Ok((item, usage)) => {
                    images.push(item);
                    merge_usage(&mut total_usage, usage);
                }
                Err(err) => {
                    batch_cancel.cancel();
                    return Err(err);
                }
            }
        }
        Ok((images, total_usage))
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_one(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        request: MediaImageRequest,
        output_format: Option<ImageOutputFormat>,
        download_settings: Option<Arc<ArtifactSettings>>,
        observer: &RunObserver,
        root_request: &RootRequest,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<(GeneratedImageItem, Option<Usage>), ImageGatewayError> {
        check_execution(&cancellation, deadline)
            .map_err(ImageGatewayError::from_generation_error)?;

        let secrets = observer.protected_secrets();
        let mut context = VendorCallContext::new(cancellation.clone(), Deadline::fixed(deadline));
        context.observer = Some(observer.clone());
        context.root_request = root_request.clone();

        let execution = self
            .gateway
            .execute_vendor_route(
                principal,
                route,
                VendorRequest::MediaImage(request),
                context,
            )
            .await
            .map_err(|error| {
                ImageGatewayError::from_generation_error(vendor_route_error(
                    error,
                    &cancellation,
                    deadline,
                    Some(&secrets),
                ))
            })?;

        let response = match execution.output {
            OperationOutput::MediaImage(response) => response,
            _ => {
                return Err(ImageGatewayError::bad_gateway(
                    "invalid_generation_output",
                    "Image generation returned an unexpected operation result",
                ));
            }
        };

        let [
            MediaArtifact {
                media_type,
                bytes,
                upstream_ref: _,
                metadata: _,
            },
        ] = response.artifacts.try_into().map_err(|_| {
            ImageGatewayError::bad_gateway(
                "invalid_generation_output",
                "Image generation must return exactly one image",
            )
        })?;

        let bytes = Bytes::from(bytes);
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            return Err(ImageGatewayError::bad_gateway(
                "invalid_generation_output",
                "Generated image has an invalid size",
            ));
        }

        let (actual_mime, _width, _height) = inspect_image_async(
            bytes.clone(),
            Some(media_type),
            "generated image",
            &cancellation,
            deadline,
        )
        .await
        .map_err(ImageGatewayError::from_generation_error)?;

        let (final_bytes, final_mime) =
            transcode_image_if_needed(bytes, actual_mime, output_format, &cancellation, deadline)
                .await?;

        let download_url = if let Some(download_settings) = download_settings {
            check_execution(&cancellation, deadline)
                .map_err(ImageGatewayError::from_generation_error)?;
            let _publication_guard =
                execution.publication.write_fence().await.map_err(|error| {
                    ImageGatewayError::from_generation_error(publication_error(
                        error,
                        &cancellation,
                        deadline,
                    ))
                })?;
            let retention = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(ImageGatewayError::from_generation_error(interruption(deadline)));
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    return Err(ImageGatewayError::from_generation_error(deadline_error()));
                }
                result = crate::media::ingest::retention(&self.gateway) => {
                    result.map_err(|err| ImageGatewayError::from_generation_error(output_storage_error(err)))?
                }
            };
            let store = self.gateway.artifact_store().ok_or_else(|| {
                ImageGatewayError::service_unavailable(
                    "artifact_storage_failed",
                    "Artifact storage is unavailable",
                )
            })?;
            let size = final_bytes.len() as u64;
            let artifact = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(ImageGatewayError::from_generation_error(interruption(deadline)));
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    return Err(ImageGatewayError::from_generation_error(deadline_error()));
                }
                result = store.ingest(
                    principal,
                    &final_mime,
                    Some(size),
                    bytes_stream(final_bytes.clone()),
                    retention,
                ) => {
                    result.map_err(|err| ImageGatewayError::from_generation_error(output_storage_error(err)))?
                }
            };
            let download = store
                .download_relay(principal, &artifact.id, retention, &download_settings)
                .await
                .map_err(|error| {
                    ImageGatewayError::service_unavailable(
                        "artifact_download_failed",
                        format!("Image was stored, but download URL issuance failed: {error}"),
                    )
                })?;
            Some(download.url)
        } else {
            None
        };

        Ok((
            GeneratedImageItem {
                bytes: final_bytes,
                mime_type: final_mime,
                revised_prompt: response.revised_prompt,
                download_url,
            },
            response.usage,
        ))
    }
}

fn reject_ingress(mut observer: IngressObserver, stage: &str, err: &ImageGatewayError) {
    observer.reject_pending(RejectedOutcome {
        stage: stage.to_owned(),
        code: err.code.to_owned(),
        status_code: err.status_code,
        failure: Some(FailureDiagnostic::platform(
            err.code,
            &err.message,
            err.status_code,
        )),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("encode png");
        cursor.into_inner()
    }

    #[test]
    fn openai_size_maps_standard_and_custom_dimensions() {
        assert_eq!(parse_openai_size("auto").unwrap(), (None, None));
        assert_eq!(
            parse_openai_size("1024x1024").unwrap(),
            (
                Some(MediaImageAspectRatio::Square),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("1024x1536").unwrap(),
            (
                Some(MediaImageAspectRatio::Portrait2x3),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("1536x1024").unwrap(),
            (
                Some(MediaImageAspectRatio::Landscape3x2),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("864x1152").unwrap(),
            (
                Some(MediaImageAspectRatio::Portrait),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("1152x864").unwrap(),
            (
                Some(MediaImageAspectRatio::Landscape),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("1792x1024").unwrap(),
            (
                Some(MediaImageAspectRatio::Wide),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("1024x1792").unwrap(),
            (
                Some(MediaImageAspectRatio::Tall),
                Some(MediaImageResolution::OneK)
            )
        );
        assert_eq!(
            parse_openai_size("2048x2048").unwrap(),
            (
                Some(MediaImageAspectRatio::Square),
                Some(MediaImageResolution::TwoK)
            )
        );
        assert_eq!(
            parse_openai_size("4096x4096").unwrap(),
            (
                Some(MediaImageAspectRatio::Square),
                Some(MediaImageResolution::FourK)
            )
        );
        assert!(parse_openai_size("invalid").is_err());
        assert!(parse_openai_size("0x1024").is_err());
    }

    #[test]
    fn gemini_image_request_collects_ordered_inline_data_across_turns() {
        let png = tiny_png_bytes();
        let b64 = BASE64_STANDARD.encode(&png);
        let body = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        { "text": "Draw a cabin" },
                        { "inlineData": { "mimeType": "image/png", "data": b64 } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "inline_data": { "mime_type": "image/png", "data": b64 } }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        { "text": "Change background to snow" }
                    ]
                }
            ],
            "generationConfig": {
                "responseModalities": ["TEXT", "IMAGE"],
                "candidateCount": 2,
                "imageConfig": {
                    "aspectRatio": "16:9",
                    "imageSize": "2K"
                }
            }
        });
        let parsed = parse_gemini_image_request("nano-banana", &body).expect("valid gemini image");
        assert_eq!(parsed.prompt, "Draw a cabin\nChange background to snow");
        assert_eq!(parsed.references.len(), 2);
        assert_eq!(parsed.count, 2);
        assert_eq!(parsed.aspect_ratio, Some(MediaImageAspectRatio::Wide));
        assert_eq!(parsed.resolution, Some(MediaImageResolution::TwoK));
    }

    #[test]
    fn openai_edit_rejects_mask_and_invalid_count() {
        let png = Bytes::from(tiny_png_bytes());
        let err = validate_openai_fields(
            "img".into(),
            "edit".into(),
            vec![RawReferenceImage {
                bytes: png.clone(),
                declared_mime: Some("image/png".into()),
            }],
            true,
            Some(1),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect_err("mask should fail");
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("mask"));

        let err = validate_openai_fields(
            "img".into(),
            "edit".into(),
            vec![RawReferenceImage {
                bytes: png,
                declared_mime: None,
            }],
            false,
            Some(11),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect_err("n=11 should fail");
        assert_eq!(err.status_code, 400);
    }

    #[test]
    fn openai_background_and_aspect_ratio_validation_enforces_contracts() {
        assert_eq!(
            parse_aspect_ratio("2:3", "aspect_ratio").unwrap(),
            MediaImageAspectRatio::Portrait2x3
        );
        assert_eq!(
            parse_aspect_ratio("3:2", "aspect_ratio").unwrap(),
            MediaImageAspectRatio::Landscape3x2
        );
        assert_eq!(parse_background(None).unwrap(), None);
        assert_eq!(
            parse_background(Some("transparent")).unwrap(),
            Some(MediaImageBackground::Transparent)
        );
        assert_eq!(
            parse_background(Some("OPAQUE")).unwrap(),
            Some(MediaImageBackground::Opaque)
        );
        assert_eq!(
            parse_background(Some("auto")).unwrap(),
            Some(MediaImageBackground::Auto)
        );
        let invalid_bg = parse_background(Some("checkerboard")).unwrap_err();
        assert_eq!(invalid_bg.status_code, 400);
        assert_eq!(invalid_bg.param.as_deref(), Some("background"));

        let conflict = validate_openai_fields(
            "img".into(),
            "logo".into(),
            Vec::new(),
            false,
            None,
            None,
            None,
            Some("jpeg".into()),
            None,
            None,
            Some("transparent".into()),
        )
        .expect_err("transparent + jpeg must fail");
        assert_eq!(conflict.status_code, 400);
        assert_eq!(conflict.code, "invalid_request_error");
        assert_eq!(conflict.param.as_deref(), Some("output_format"));

        let ok = validate_openai_fields(
            "img".into(),
            "logo".into(),
            Vec::new(),
            false,
            None,
            None,
            None,
            Some("png".into()),
            Some("2:3".into()),
            None,
            Some("transparent".into()),
        )
        .expect("transparent + png should succeed");
        assert_eq!(ok.aspect_ratio, Some(MediaImageAspectRatio::Portrait2x3));
        assert_eq!(ok.background, Some(MediaImageBackground::Transparent));
    }

    #[test]
    fn parse_json_reference_image_accepts_data_uri_and_raw_base64() {
        let png = tiny_png_bytes();
        let b64 = BASE64_STANDARD.encode(&png);
        let from_uri =
            parse_json_reference_image(&format!("data:image/png;base64,{b64}")).expect("data uri");
        assert_eq!(from_uri.declared_mime.as_deref(), Some("image/png"));
        assert_eq!(from_uri.bytes.as_ref(), png.as_slice());

        let from_raw = parse_json_reference_image(&b64).expect("raw base64");
        assert_eq!(from_raw.declared_mime, None);
        assert_eq!(from_raw.bytes.as_ref(), png.as_slice());

        // URL-safe unpadded base64 (used by official `google-genai` Python SDK `Part.from_bytes`).
        let url_safe =
            BASE64_URL_SAFE_NO_PAD.encode(b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\xfb\xfe\xff");
        let from_url_safe =
            parse_json_reference_image(&url_safe).expect("url-safe unpadded base64");
        assert_eq!(
            from_url_safe.bytes.as_ref(),
            b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\xfb\xfe\xff"
        );
    }

    #[test]
    fn encode_openai_and_gemini_responses_format_outputs_and_usage() {
        let png = Bytes::from(tiny_png_bytes());
        let result = ClientImageResult {
            created: 1_700_000_000,
            model: "img-route".into(),
            images: vec![
                GeneratedImageItem {
                    bytes: png.clone(),
                    mime_type: "image/png".into(),
                    revised_prompt: Some("revised".into()),
                    download_url: Some("https://gw.example/v1/artifacts/downloads/tok1".into()),
                },
                GeneratedImageItem {
                    bytes: png,
                    mime_type: "image/png".into(),
                    revised_prompt: None,
                    download_url: Some("https://gw.example/v1/artifacts/downloads/tok2".into()),
                },
            ],
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 20,
                total_tokens: 30,
                required_components_known: true,
                cache_read_tokens: None,
                reasoning_tokens: None,
                cache_creation_tokens: None,
                server_tool_use: None,
            }),
        };

        let url_json = encode_openai_response(&result, ImageResponseFormat::Url);
        assert_eq!(url_json["data"].as_array().unwrap().len(), 2);
        assert_eq!(
            url_json["data"][0]["url"],
            "https://gw.example/v1/artifacts/downloads/tok1"
        );
        assert_eq!(url_json["data"][0]["revised_prompt"], "revised");
        assert_eq!(url_json["usage"]["total_tokens"], 30);

        let b64_json = encode_openai_response(&result, ImageResponseFormat::B64Json);
        assert!(b64_json["data"][0]["b64_json"].as_str().is_some());

        let gemini_json = encode_gemini_response(&result);
        assert_eq!(gemini_json["candidates"].as_array().unwrap().len(), 2);
        assert_eq!(
            gemini_json["candidates"][0]["content"]["parts"][0]["inlineData"]["mimeType"],
            "image/png"
        );
        assert_eq!(gemini_json["candidates"][1]["index"], 1);
        assert_eq!(gemini_json["usageMetadata"]["totalTokenCount"], 30);
    }
}
