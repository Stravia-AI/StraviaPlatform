use std::borrow::Cow;
use std::collections::BTreeMap;

use base64::Engine;
use serde::Serialize;
use serde_json::Value;
use stravia_vendor_sdk::{
    GuestHost, MediaArtifact, MediaImageBackground, MediaImageRequest, MediaImageResponse,
    ProviderSnapshot,
};

use super::{
    auth, codex, endpoint, ensure_success, invalid, require_codex_protocol, required_model,
    unsupported,
};

/// Official Codex CLI 0.177.3 (`codex-rs/ext/image-generation/src/tool.rs`)
/// image model identifier sent to `/backend-api/codex/images/{generations,edits}`.
pub(crate) const IMAGE_MODEL: &str = "gpt-image-2";

/// Official Codex CLI 0.177.3 (`MAX_EDIT_IMAGES`) cap applied uniformly to all
/// Codex image generation models.
pub(crate) const IMAGE_REFERENCE_LIMIT: usize = 5;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENCODED_IMAGE_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;
// Non-streaming Images API JSON carries one `b64_json` image plus small metadata.
const MAX_RESPONSE_BYTES: usize = MAX_ENCODED_IMAGE_BYTES + 2 * 1024 * 1024;

#[derive(Serialize)]
struct ImageGenerationBody<'a> {
    prompt: &'a str,
    background: &'static str,
    model: &'a str,
    quality: &'static str,
    size: &'static str,
}

#[derive(Serialize)]
struct ImageReferenceBody {
    image_url: String,
}

#[derive(Serialize)]
struct ImageEditBody<'a> {
    images: Vec<ImageReferenceBody>,
    prompt: &'a str,
    background: &'static str,
    model: &'a str,
    quality: &'static str,
    size: &'static str,
}

pub(super) fn generate(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: MediaImageRequest,
) -> Result<MediaImageResponse, stravia_vendor_sdk::PluginError> {
    require_codex_protocol(provider)?;
    if auth::is_free_plan(provider) {
        return Err(unsupported(
            "Codex image generation requires a paid ChatGPT plan and is unavailable on the Free plan",
        ));
    }
    let model = required_model(provider)?;
    let (path, payload) = encode_request(model, &request)?;
    let mut session = codex::NativeSession::new(provider, codex::BodyOperation::Http);
    session.resolve_identity(host, provider)?;
    let headers = codex::images_request_fields(provider, &session, model)?;
    host.emit_started()?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(&provider.base_url, path),
            headers,
            body: payload,
        },
        &codex::http_options()?,
    )?;
    ensure_success(&response, "Codex image generation")?;
    let response_headers = response.headers()?;
    let bytes = stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES)?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("Codex image generation returned invalid JSON"))?;
    image_result(&body, &response_headers)
}

fn encode_request(
    model: &str,
    request: &MediaImageRequest,
) -> Result<(&'static str, Vec<u8>), stravia_vendor_sdk::PluginError> {
    if request.prompt.trim().is_empty() {
        return Err(invalid("image prompt must not be empty"));
    }
    if request.references.len() > IMAGE_REFERENCE_LIMIT {
        return Err(invalid(format!(
            "Codex image editing accepts at most {IMAGE_REFERENCE_LIMIT} reference images"
        )));
    }
    // Official Codex CLI 0.177.3 (`tool.rs:request_for_call_args`) always sends
    // `quality: "auto"`, `size: "auto"`, and `background: "transparent" | "opaque"`.
    // When the caller specifies an aspect ratio, append it to the prompt so
    // `gpt-image-2-codex` selects the requested canvas proportions under `size: "auto"`.
    let prompt: Cow<'_, str> = match request.aspect_ratio {
        Some(ratio) => Cow::Owned(format!(
            "{}\n\nAspect ratio: {}.",
            request.prompt.trim_end(),
            ratio.as_str()
        )),
        None => Cow::Borrowed(&request.prompt),
    };
    let background = match request.background {
        Some(MediaImageBackground::Transparent) => "transparent",
        Some(MediaImageBackground::Opaque | MediaImageBackground::Auto) | None => "opaque",
    };
    if request.references.is_empty() {
        let body = ImageGenerationBody {
            prompt: &prompt,
            background,
            model,
            quality: "auto",
            size: "auto",
        };
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| invalid("Codex image request could not be encoded"))?;
        Ok(("/images/generations", bytes))
    } else {
        let mut images = Vec::with_capacity(request.references.len());
        for reference in &request.references {
            let media_type = reference.media_type.trim().to_ascii_lowercase();
            if !media_type.starts_with("image/") || reference.bytes.is_empty() {
                return Err(invalid(
                    "Codex reference images must contain non-empty image bytes",
                ));
            }
            let encoded = base64::engine::general_purpose::STANDARD.encode(&reference.bytes);
            images.push(ImageReferenceBody {
                image_url: format!("data:{media_type};base64,{encoded}"),
            });
        }
        let body = ImageEditBody {
            images,
            prompt: &prompt,
            background,
            model,
            quality: "auto",
            size: "auto",
        };
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| invalid("Codex image edit request could not be encoded"))?;
        Ok(("/images/edits", bytes))
    }
}

fn image_result(
    response: &Value,
    response_headers: &stravia_vendor_sdk::net::Fields,
) -> Result<MediaImageResponse, stravia_vendor_sdk::PluginError> {
    let items = response
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("image generation returned no image data"))?;
    if items.len() != 1 {
        return Err(invalid("image generation must return exactly one image"));
    }
    let item = &items[0];
    let encoded = item
        .get("b64_json")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("image generation returned no image bytes"))?;
    let encoded = encoded
        .split_once(',')
        .filter(|(prefix, _)| prefix.starts_with("data:image/"))
        .map_or(encoded, |(_, data)| data);
    if encoded.len() > MAX_ENCODED_IMAGE_BYTES {
        return Err(invalid("image generation exceeded the 32 MiB image limit"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| invalid("image generation returned invalid base64"))?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(invalid("image generation returned an invalid image size"));
    }
    let (format, media_type, width, height) = detect_image(&bytes)
        .ok_or_else(|| invalid("image generation did not return a valid image"))?;
    let mut metadata = BTreeMap::new();
    metadata.insert("format".into(), Value::String(format.into()));
    metadata.insert("width".into(), Value::from(width));
    metadata.insert("height".into(), Value::from(height));
    for key in ["model", "quality", "size", "background"] {
        if let Some(value) = response.get(key).and_then(Value::as_str)
            && !value.is_empty()
        {
            metadata.insert(key.into(), Value::String(value.into()));
        }
    }
    let upstream_ref = item
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            response_headers
                .get("x-codex-imagegen-request-id")
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
    let revised_prompt = item
        .get("revised_prompt")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(MediaImageResponse {
        artifacts: vec![MediaArtifact {
            media_type: media_type.into(),
            bytes,
            upstream_ref,
            metadata,
        }],
        revised_prompt,
        usage: codex::usage_from_response(response),
    })
}

fn detect_image(bytes: &[u8]) -> Option<(&'static str, &'static str, u32, u32)> {
    if let Some((w, h)) = png_dimensions(bytes) {
        return Some(("png", "image/png", w, h));
    }
    if let Some((w, h)) = webp_dimensions(bytes) {
        return Some(("webp", "image/webp", w, h));
    }
    if let Some((w, h)) = jpeg_dimensions(bytes) {
        return Some(("jpeg", "image/jpeg", w, h));
    }
    None
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let (width, height) = match &bytes[12..16] {
        b"VP8X" => (
            u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1,
            u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1,
        ),
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2f => {
            let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
            ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        }
        b"VP8 " if bytes.len() >= 30 && &bytes[23..26] == b"\x9d\x01\x2a" => (
            u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff),
            u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff),
        ),
        _ => return None,
    };
    (width > 0 && height > 0).then_some((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut index = 2;
    while index + 1 < bytes.len() {
        while index < bytes.len() && bytes[index] != 0xff {
            index += 1;
        }
        while index < bytes.len() && bytes[index] == 0xff {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let marker = bytes[index];
        index += 1;
        if matches!(marker, 0xd8 | 0xd9 | 0x01 | 0xd0..=0xd7) {
            continue;
        }
        if index + 2 > bytes.len() {
            break;
        }
        let length = usize::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        if length < 2 || index + length > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xc0 | 0xc1
                | 0xc2
                | 0xc3
                | 0xc5
                | 0xc6
                | 0xc7
                | 0xc9
                | 0xca
                | 0xcb
                | 0xcd
                | 0xce
                | 0xcf
        ) {
            if length < 7 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]));
            return (width > 0 && height > 0).then_some((width, height));
        }
        index += length;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stravia_vendor_sdk::MediaReference;

    fn sample_png() -> Vec<u8> {
        let mut png = Vec::with_capacity(24);
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1536u32.to_be_bytes());
        png.extend_from_slice(&1024u32.to_be_bytes());
        png
    }

    #[test]
    fn encode_generate_matches_official_0_177_3_wire_shape() {
        let request = MediaImageRequest {
            prompt: "A simple blue circle".into(),
            references: Vec::new(),
            aspect_ratio: None,
            resolution: None,
            background: None,
        };
        let (path, body) = encode_request(IMAGE_MODEL, &request).expect("encoded generate");
        assert_eq!(path, "/images/generations");
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            r#"{"prompt":"A simple blue circle","background":"opaque","model":"gpt-image-2","quality":"auto","size":"auto"}"#
        );

        let sized_and_transparent = MediaImageRequest {
            prompt: "Portrait icon".into(),
            references: Vec::new(),
            aspect_ratio: Some(stravia_vendor_sdk::MediaImageAspectRatio::Portrait2x3),
            resolution: Some(stravia_vendor_sdk::MediaImageResolution::FourK),
            background: Some(MediaImageBackground::Transparent),
        };
        let (path, body) =
            encode_request(IMAGE_MODEL, &sized_and_transparent).expect("encoded sized");
        assert_eq!(path, "/images/generations");
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["prompt"], "Portrait icon\n\nAspect ratio: 2:3.");
        assert_eq!(parsed["size"], "auto");
        assert_eq!(parsed["quality"], "auto");
        assert_eq!(parsed["background"], "transparent");
    }

    #[test]
    fn encode_edit_uses_data_urls_auto_size_quality_and_enforces_reference_limit() {
        let png = sample_png();
        let request = MediaImageRequest {
            prompt: "Change blue circle to red square".into(),
            references: vec![MediaReference {
                media_type: "image/png".into(),
                bytes: png.clone(),
            }],
            aspect_ratio: Some(stravia_vendor_sdk::MediaImageAspectRatio::Landscape3x2),
            resolution: Some(stravia_vendor_sdk::MediaImageResolution::TwoK),
            background: Some(MediaImageBackground::Transparent),
        };
        let (path, body) = encode_request(IMAGE_MODEL, &request).expect("encoded edit");
        assert_eq!(path, "/images/edits");
        let raw = std::str::from_utf8(&body).unwrap();
        assert!(raw.starts_with(r#"{"images":[{"image_url":"data:image/png;base64,"#));
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["prompt"],
            "Change blue circle to red square\n\nAspect ratio: 3:2."
        );
        assert_eq!(parsed["size"], "auto");
        assert_eq!(parsed["quality"], "auto");
        assert_eq!(parsed["background"], "transparent");
        assert_eq!(parsed["model"], IMAGE_MODEL);

        let too_many = MediaImageRequest {
            prompt: "Too many".into(),
            references: (0..6)
                .map(|_| MediaReference {
                    media_type: "image/png".into(),
                    bytes: png.clone(),
                })
                .collect(),
            aspect_ratio: None,
            resolution: None,
            background: None,
        };
        assert!(encode_request(IMAGE_MODEL, &too_many).is_err());
    }

    #[test]
    fn reference_limits_and_transparent_flag_match_descriptor_for_all_models() {
        let descriptor = crate::descriptor().providers.remove(0);
        assert!(descriptor.image_reference_limits.is_empty());
        assert_eq!(descriptor.default_image_reference_limit, Some(5));
        assert!(descriptor.supports_transparent_image_background);
        for model in [IMAGE_MODEL, "unknown-image-model", "gpt-image-2-preview"] {
            assert_eq!(descriptor.max_image_references(model), 5);
            let mut request = MediaImageRequest {
                prompt: "Edit the references".into(),
                references: (0..5)
                    .map(|_| MediaReference {
                        media_type: "image/png".into(),
                        bytes: sample_png(),
                    })
                    .collect(),
                aspect_ratio: None,
                resolution: None,
                background: Some(MediaImageBackground::Auto),
            };
            let (path, body) = encode_request(model, &request).unwrap();
            assert_eq!(path, "/images/edits");
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["background"], "opaque");
            assert_eq!(body["images"].as_array().unwrap().len(), 5);
            request.references.push(request.references[0].clone());
            assert!(matches!(
                encode_request(model, &request).unwrap_err().kind,
                stravia_vendor_sdk::ErrorKind::Invalid
            ));
        }
    }

    #[test]
    fn image_result_parses_official_images_api_response() {
        let png = sample_png();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let response = json!({
            "created": 1796832188,
            "background": "opaque",
            "data": [{
                "b64_json": encoded,
                "generation_id": "29d212eb-31e5-4d51-a4cd-6f8da414976b"
            }],
            "model": "gpt-image-2-codex",
            "output_format": "png",
            "quality": "low",
            "size": "1536x1024",
            "usage": {
                "input_tokens": 32,
                "output_tokens": 343,
                "total_tokens": 375
            }
        });
        let headers = stravia_vendor_sdk::net::Fields::new();
        let result = image_result(&response, &headers).expect("decoded response");
        assert_eq!(result.artifacts.len(), 1);
        let artifact = &result.artifacts[0];
        assert_eq!(artifact.media_type, "image/png");
        assert_eq!(artifact.bytes, png);
        assert_eq!(
            artifact.upstream_ref.as_deref(),
            Some("29d212eb-31e5-4d51-a4cd-6f8da414976b")
        );
        assert_eq!(artifact.metadata["format"], json!("png"));
        assert_eq!(artifact.metadata["width"], json!(1536));
        assert_eq!(artifact.metadata["height"], json!(1024));
        assert_eq!(artifact.metadata["model"], json!("gpt-image-2-codex"));
        assert_eq!(artifact.metadata["quality"], json!("low"));
        assert_eq!(artifact.metadata["size"], json!("1536x1024"));
        assert_eq!(artifact.metadata["background"], json!("opaque"));
        let usage = result.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 32);
        assert_eq!(usage.completion_tokens, 343);
        assert_eq!(usage.total_tokens, 375);
    }

    #[test]
    fn image_result_falls_back_to_request_id_header_and_rejects_bad_counts() {
        let png = sample_png();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut headers = stravia_vendor_sdk::net::Fields::new();
        headers.append(
            "x-codex-imagegen-request-id",
            b"eba7b892-4ede-4626-bf14-1d619aa1f3a2".to_vec(),
        );
        let response = json!({
            "data": [{ "b64_json": encoded }]
        });
        let result = image_result(&response, &headers).expect("fallback ref");
        assert_eq!(
            result.artifacts[0].upstream_ref.as_deref(),
            Some("eba7b892-4ede-4626-bf14-1d619aa1f3a2")
        );

        let empty = json!({ "data": [] });
        assert!(image_result(&empty, &headers).is_err());
        let multiple = json!({ "data": [{ "b64_json": encoded }, { "b64_json": encoded }] });
        assert!(image_result(&multiple, &headers).is_err());
    }
}
