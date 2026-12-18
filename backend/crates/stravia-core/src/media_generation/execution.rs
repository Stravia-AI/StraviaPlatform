use std::{io::Cursor, time::Instant};

use bytes::Bytes;
use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use serde_json::{Value, json};
use stravia_runtime_contract::{
    CancellationToken, Principal,
    artifact::{ArtifactError, ArtifactId, bytes_stream},
    protocol::ir::{AiItem, AiRequest, ContentBlock, MediaSource, MessageContent, Role},
};
use stravia_vendor_sdk::{
    MediaArtifact, MediaImageAspectRatio, MediaImageBackground, MediaImageRequest,
    MediaImageResolution, MediaReference, OperationOutput,
};

use super::{GenerationError, config};
use crate::{
    Gateway,
    plugin::{VendorCallContext, VendorRequest},
};

pub(super) const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_REFERENCE_BYTES: usize = 160 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 25_000_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGenerateRequest {
    #[serde(rename = "type")]
    media_type: String,
    model: String,
    input: Value,
}

pub(crate) enum GenerateRequest {
    Image(String, ImageInput),
    Speech(String, SpeechInput),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageInput {
    prompt: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    aspect_ratio: Option<MediaImageAspectRatio>,
    #[serde(default, deserialize_with = "optional_non_null")]
    resolution: Option<MediaImageResolution>,
    #[serde(default, deserialize_with = "optional_non_null")]
    background: Option<MediaImageBackground>,
    #[serde(default, deserialize_with = "optional_non_null")]
    reference_images: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechInput {
    text: String,
    #[serde(default, deserialize_with = "optional_non_null")]
    voice: Option<crate::audio_speech::VoiceInput>,
    #[serde(default, deserialize_with = "optional_non_null")]
    instructions: Option<String>,
    #[serde(default, deserialize_with = "optional_non_null")]
    speed: Option<f32>,
    #[serde(default, deserialize_with = "optional_non_null")]
    format: Option<String>,
}

fn optional_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub(crate) fn validate_input(input: &Value) -> Result<(), GenerationError> {
    parse_input(input).map(|_| ())
}

pub(crate) fn parse_input(input: &Value) -> Result<GenerateRequest, GenerationError> {
    let raw = RawGenerateRequest::deserialize(input).map_err(|error| {
        GenerationError::new(
            "invalid_generation_input",
            format!("Invalid media generation input: {error}"),
        )
    })?;
    if raw.model.trim().is_empty() {
        return Err(GenerationError::new(
            "invalid_generation_input",
            "model must be a non-empty Route ID",
        ));
    }
    match raw.media_type.as_str() {
        "image" => {
            let input = ImageInput::deserialize(raw.input).map_err(|error| {
                GenerationError::new(
                    "invalid_generation_input",
                    format!("Invalid image generation input: {error}"),
                )
            })?;
            if input.prompt.trim().is_empty() {
                return Err(GenerationError::new(
                    "invalid_generation_input",
                    "Image prompt must not be empty",
                ));
            }
            let references = input.reference_images.as_deref().unwrap_or_default();
            if references.iter().any(|reference| {
                if reference.starts_with("stravia://artifacts/") {
                    ArtifactId::from_reference(reference).is_err()
                } else if reference.starts_with("stravia://")
                    || reference.starts_with("sa:")
                    || reference.starts_with("https://stravia/artifact/")
                {
                    true
                } else {
                    !url::Url::parse(reference)
                        .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
                }
            }) {
                return Err(GenerationError::new(
                    "invalid_reference_image",
                    "Reference images must be plain Artifact References without selectors, or public HTTP(S) URLs",
                ));
            }
            Ok(GenerateRequest::Image(raw.model, input))
        }
        "speech" => {
            let input = SpeechInput::deserialize(raw.input).map_err(|error| {
                GenerationError::new(
                    "invalid_generation_input",
                    format!("Invalid speech generation input: {error}"),
                )
            })?;
            let probe = crate::audio_speech::SpeechArtifactRequest {
                text: input.text.clone(),
                voice: input.voice.clone(),
                instructions: input.instructions.clone(),
                speed: input.speed,
                format: input.format.clone(),
            };
            crate::audio_speech::validate_speech_artifact_request("speech", &probe)
                .map_err(|error| GenerationError::new(error.code, error.message))?;
            Ok(GenerateRequest::Speech(raw.model, input))
        }
        _ => Err(GenerationError::new(
            "unsupported_generation_type",
            "Only image and speech generation are supported",
        )),
    }
}

pub(crate) async fn generate_parsed(
    gateway: &Gateway,
    input: GenerateRequest,
    principal: Principal,
    cancellation: CancellationToken,
    deadline: Instant,
) -> Result<Value, GenerationError> {
    match input {
        GenerateRequest::Image(model, input) => {
            generate_image_parsed(gateway, model, input, principal, cancellation, deadline).await
        }
        GenerateRequest::Speech(model, input) => {
            generate_speech_parsed(gateway, model, input, principal, cancellation, deadline).await
        }
    }
}

async fn generate_speech_parsed(
    gateway: &Gateway,
    model: String,
    input: SpeechInput,
    principal: Principal,
    cancellation: CancellationToken,
    deadline: Instant,
) -> Result<Value, GenerationError> {
    let route = config::validated_route_for_principal(
        gateway,
        &principal,
        config::MediaGenerationKind::Speech,
        &model,
    )
    .await?;
    let download_settings = crate::media::ingest::settings(gateway)
        .await
        .map_err(|error| {
            GenerationError::new("artifact_download_unavailable", error.to_string())
        })?;
    download_settings.validate_for_save().map_err(|error| {
        GenerationError::new("artifact_download_unavailable", error.to_string())
    })?;
    check_execution(&cancellation, deadline)?;

    let observation_request = reference_request(
        route.model_id.clone().into(),
        input.text.clone(),
        Vec::new(),
    );
    let scope = crate::public_tools::bridge::StandaloneToolObservationScope::enter(gateway, || {
        crate::public_tools::bridge::StandaloneToolObservation {
            run_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::RUN,
            ),
            principal: principal.clone(),
            tool_name: super::platform::TOOL_NAME.to_owned(),
            route_id: route.model_id.to_string(),
            model_display_name: route.display_name.clone(),
            client_request: observation_request.clone(),
        }
    })
    .await;
    let observer = scope.observer();
    let speech_request = crate::audio_speech::SpeechArtifactRequest {
        text: input.text,
        voice: input.voice,
        instructions: input.instructions,
        speed: input.speed,
        format: input.format,
    };

    scope
        .run(
            async {
                let result = gateway
                    .audio_speech()
                    .execute_speech_to_artifact_observed(
                        &principal,
                        route.model_id.as_str(),
                        speech_request,
                        Some(observer),
                        None,
                        cancellation.clone(),
                        stravia_runtime_contract::Deadline::fixed(deadline),
                    )
                    .await
                    .map_err(|error| speech_route_error(error, &cancellation, deadline))?;

                let mut media = json!({});
                if let Some(duration_ms) = result.audio_duration_ms {
                    media["duration_ms"] = json!(duration_ms);
                }
                let mut value = json!({
                    "path": result.artifact_id.reference(),
                    "mime_type": result.mime_type,
                    "size": result.size_bytes,
                    "media": media,
                    "voice_used": result.voice_used,
                });

                let retention = crate::media::ingest::retention(gateway)
                    .await
                    .map_err(|error| {
                        let mut failure = GenerationError::new(
                            "artifact_download_failed",
                            format!(
                                "Speech was generated and stored, but its download link could not be issued: {error}. Use the retained Artifact reference to obtain a new download link; do not regenerate the speech."
                            ),
                        );
                        failure.artifact = Some(value.clone());
                        failure
                    })?;
                let store = gateway.artifact_store().ok_or_else(|| {
                    let mut failure = GenerationError::new(
                        "artifact_download_failed",
                        "Speech was generated and stored, but artifact storage is unavailable to issue a download link. Use the retained Artifact reference to obtain a new download link; do not regenerate the speech.",
                    );
                    failure.artifact = Some(value.clone());
                    failure
                })?;
                let download = store
                    .download_relay(&principal, &result.artifact_id, retention, &download_settings)
                    .await
                    .map_err(|error| {
                        let mut failure = GenerationError::new(
                            "artifact_download_failed",
                            format!(
                                "Speech was generated and stored, but its download link could not be issued: {error}. Use the retained Artifact reference to obtain a new download link; do not regenerate the speech."
                            ),
                        );
                        failure.artifact = Some(value.clone());
                        failure
                    })?;
                value["download_url"] = Value::String(download.url);
                Ok::<Value, GenerationError>(value)
            },
            |result| {
                let status = match result {
                    Ok(_) => "completed",
                    Err(error) if error.code == "cancelled" => "cancelled",
                    Err(_) => "failed",
                };
                let reason = result.as_ref().err().map(|error| error.code.to_owned());
                (status, reason)
            },
        )
        .await
}

fn speech_route_error(
    error: crate::audio_speech::AudioSpeechError,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> GenerationError {
    if error.code == "cancelled" || cancellation.is_cancelled() {
        return interruption(deadline);
    }
    if error.code == "timeout" || Instant::now() >= deadline {
        return deadline_error();
    }
    GenerationError::new(error.code, error.message)
}

async fn generate_image_parsed(
    gateway: &Gateway,
    model: String,
    input: ImageInput,
    principal: Principal,
    cancellation: CancellationToken,
    deadline: Instant,
) -> Result<Value, GenerationError> {
    let references = input.reference_images.unwrap_or_default();
    let route = config::validated_route_for_principal(
        gateway,
        &principal,
        config::MediaGenerationKind::Image,
        &model,
    )
    .await?;
    check_execution(&cancellation, deadline)?;
    gateway
        .validate_vendor_image_request(
            &route,
            references.len(),
            input.background == Some(MediaImageBackground::Transparent),
        )
        .await
        .map_err(|error| vendor_route_error(error.into(), &cancellation, deadline, None))?;
    let download_settings = crate::media::ingest::settings(gateway)
        .await
        .map_err(|error| {
            GenerationError::new("artifact_download_unavailable", error.to_string())
        })?;
    download_settings.validate_for_save().map_err(|error| {
        GenerationError::new("artifact_download_unavailable", error.to_string())
    })?;
    check_execution(&cancellation, deadline)?;

    let mut observation_request = reference_request(
        route.model_id.clone().into(),
        input.prompt.clone(),
        references,
    );
    let scope = crate::public_tools::bridge::StandaloneToolObservationScope::enter(gateway, || {
        crate::public_tools::bridge::StandaloneToolObservation {
            run_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::RUN,
            ),
            principal: principal.clone(),
            tool_name: super::platform::TOOL_NAME.to_owned(),
            route_id: route.model_id.to_string(),
            model_display_name: route.display_name.clone(),
            client_request: observation_request.clone(),
        }
    })
    .await;
    let observer = scope.observer();
    let result = scope
        .run(
            async {
                normalize_references(
                    gateway,
                    &principal,
                    &mut observation_request,
                    &cancellation,
                    deadline,
                )
                .await?;
                let references = materialize_references(
                    gateway,
                    &principal,
                    &observation_request,
                    &cancellation,
                    deadline,
                )
                .await?;
                let request = MediaImageRequest {
                    prompt: input.prompt,
                    references,
                    aspect_ratio: input.aspect_ratio,
                    resolution: input.resolution,
                    background: input.background,
                };
                let mut context = VendorCallContext::new(
                    cancellation,
                    stravia_runtime_contract::Deadline::fixed(deadline),
                );
                context.observer = Some(observer);
                generate_image(
                    gateway,
                    &route,
                    request,
                    principal,
                    deadline,
                    context,
                    &download_settings,
                )
                .await
            },
            |result| {
                let status = match result {
                    Ok(_) => "completed",
                    Err(error) if error.code == "cancelled" => "cancelled",
                    Err(_) => "failed",
                };
                let reason = result.as_ref().err().map(|error| error.code.to_owned());
                (status, reason)
            },
        )
        .await;
    result.map(|(value, _publication)| value)
}

async fn generate_image(
    gateway: &Gateway,
    route: &crate::db::models::RouteConfig,
    request: MediaImageRequest,
    principal: Principal,
    deadline: Instant,
    context: VendorCallContext,
    download_settings: &stravia_runtime_contract::artifact::ArtifactSettings,
) -> Result<(Value, tokio::sync::OwnedRwLockReadGuard<()>), GenerationError> {
    let cancellation = context.cancellation.clone();
    let secrets = context
        .observer
        .as_ref()
        .map(crate::interaction_observation::RunObserver::protected_secrets);
    let execution = gateway
        .execute_vendor_route(
            &principal,
            route,
            VendorRequest::MediaImage(request),
            context,
        )
        .await
        .map_err(|error| vendor_route_error(error, &cancellation, deadline, secrets.as_ref()))?;
    let response = match execution.output {
        OperationOutput::MediaImage(response) => response,
        _ => {
            return Err(GenerationError::new(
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
        GenerationError::new(
            "invalid_generation_output",
            "Image generation must return exactly one image",
        )
    })?;
    let bytes = Bytes::from(bytes);
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(GenerationError::new(
            "invalid_generation_output",
            "Generated image has an invalid size",
        ));
    }
    let (mime_type, width, height) = inspect_image_async(
        bytes.clone(),
        Some(media_type),
        "generated image",
        &cancellation,
        deadline,
    )
    .await?;

    check_execution(&cancellation, deadline)?;
    let publication = execution
        .publication
        .write_fence()
        .await
        .map_err(|error| publication_error(error, &cancellation, deadline))?;
    let retention = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(interruption(deadline)),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(deadline_error()),
        result = crate::media::ingest::retention(gateway) => result.map_err(output_storage_error)?,
    };
    let store = gateway.artifact_store().ok_or_else(|| {
        GenerationError::new("artifact_storage_failed", "Artifact storage is unavailable")
    })?;
    let size = bytes.len() as u64;
    let artifact = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(interruption(deadline)),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(deadline_error()),
        result = store.ingest(&principal, mime_type, Some(size), bytes_stream(bytes), retention) => {
            result.map_err(output_storage_error)?
        },
    };

    let mut value = json!({
        "path": artifact.reference(),
        "mime_type": artifact.mime_type,
        "size": artifact.size,
        "media": {
            "width": width,
            "height": height,
        },
    });
    let download = store
        .download_relay(&principal, &artifact.id, retention, download_settings)
        .await
        .map_err(|error| {
            let mut failure = GenerationError::new(
                "artifact_download_failed",
                format!("Image was generated and stored, but its download link could not be issued: {error}. Use the retained Artifact reference to obtain a new download link; do not regenerate the image."),
            );
            failure.artifact = Some(value.clone());
            failure
        })?;
    value["download_url"] = Value::String(download.url);
    Ok((value, publication))
}

fn reference_request(model: String, prompt: String, references: Vec<String>) -> AiRequest {
    let mut content = Vec::with_capacity(references.len() + 1);
    content.push(ContentBlock::Text {
        text: std::sync::Arc::new(prompt),
        cache_control: None,
    });
    content.extend(references.into_iter().map(|reference| ContentBlock::Image {
        source: MediaSource::Url(reference),
        detail: None,
        cache_control: None,
    }));
    AiRequest::new(
        model,
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Blocks(content),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    )
}

async fn normalize_references(
    gateway: &Gateway,
    principal: &Principal,
    request: &mut AiRequest,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> Result<(), GenerationError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(interruption(deadline)),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Err(deadline_error()),
        result = crate::media::ingest::normalize_request(gateway, principal, request, cancellation) => {
            result.map_err(reference_error)
        },
    }
}

async fn materialize_references(
    gateway: &Gateway,
    principal: &Principal,
    request: &AiRequest,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> Result<Vec<MediaReference>, GenerationError> {
    let retention = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(interruption(deadline)),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(deadline_error()),
        result = crate::media::ingest::retention(gateway) => result.map_err(reference_error)?,
    };
    let store = gateway.artifact_store().ok_or_else(|| {
        GenerationError::new(
            "reference_image_unavailable",
            "Artifact storage is unavailable",
        )
    })?;
    let blocks = request
        .items
        .first()
        .and_then(|item| match &item.content {
            MessageContent::Blocks(blocks) => Some(blocks.as_slice()),
            MessageContent::Text(_) => None,
        })
        .unwrap_or_default();
    let mut references = Vec::with_capacity(blocks.len().saturating_sub(1));
    let mut total_bytes = 0;
    for block in blocks {
        let ContentBlock::Image {
            source: MediaSource::Url(reference),
            ..
        } = block
        else {
            continue;
        };
        let id = ArtifactId::from_reference(reference).map_err(reference_error)?;
        let (artifact, bytes) = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(interruption(deadline)),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(deadline_error()),
            result = store.read_bytes(principal, &id, retention) => result.map_err(reference_error)?,
        };
        if artifact.size > MAX_IMAGE_BYTES as u64 || bytes.len() > MAX_IMAGE_BYTES {
            return Err(GenerationError::new(
                "unsupported_reference_image",
                "Reference image exceeds the 32 MiB limit",
            ));
        }
        total_bytes += bytes.len();
        if total_bytes > MAX_REFERENCE_BYTES {
            return Err(GenerationError::new(
                "unsupported_reference_image",
                "Reference images exceed the combined 160 MiB limit",
            ));
        }
        let (media_type, _, _) = inspect_image_async(
            bytes.clone(),
            Some(artifact.mime_type),
            "reference image",
            cancellation,
            deadline,
        )
        .await?;
        references.push(MediaReference {
            media_type: media_type.to_owned(),
            bytes: bytes.to_vec(),
        });
    }
    Ok(references)
}

fn inspect_image(
    bytes: &[u8],
    declared_mime: Option<&str>,
    label: &str,
) -> Result<(&'static str, u32, u32), GenerationError> {
    let format =
        image::guess_format(bytes).map_err(|_| image_error(label, "format is unsupported"))?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => return Err(image_error(label, "format is unsupported")),
    };
    if declared_mime.is_some_and(|declared| {
        declared
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            != mime
    }) {
        return Err(image_error(
            label,
            "declared MIME type does not match its bytes",
        ));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    limits.max_image_width = Some(MAX_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_IMAGE_EDGE);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|_| image_error(label, "could not be decoded"))?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_IMAGE_EDGE
        || height > MAX_IMAGE_EDGE
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(image_error(label, "dimensions exceed supported limits"));
    }
    image::DynamicImage::from_decoder(decoder)
        .map_err(|_| image_error(label, "could not be decoded"))?;
    Ok((mime, width, height))
}

pub(super) async fn inspect_image_async(
    bytes: Bytes,
    declared_mime: Option<String>,
    label: &'static str,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> Result<(&'static str, u32, u32), GenerationError> {
    let worker_cancellation = cancellation.clone();
    let mut inspection = tokio::task::spawn_blocking(move || {
        check_execution(&worker_cancellation, deadline)?;
        let result = inspect_image(&bytes, declared_mime.as_deref(), label)?;
        check_execution(&worker_cancellation, deadline)?;
        Ok(result)
    });
    tokio::select! {
        biased;
        result = &mut inspection => result.map_err(|_| image_error(label, "could not be decoded"))?,
        _ = cancellation.cancelled() => {
            if let Err(error) = inspection.await {
                tracing::debug!(%error, "Image inspection failed after cancellation");
            }
            Err(interruption(deadline))
        },
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            if let Err(error) = inspection.await {
                tracing::debug!(%error, "Image inspection failed after deadline");
            }
            Err(deadline_error())
        },
    }
}

fn image_error(label: &str, reason: &str) -> GenerationError {
    GenerationError::new(
        if label == "reference image" {
            "unsupported_reference_image"
        } else {
            "invalid_generation_output"
        },
        format!("The {label} {reason}"),
    )
}

fn reference_error(error: ArtifactError) -> GenerationError {
    match error {
        ArtifactError::NotFound => GenerationError::new(
            "reference_image_unavailable",
            "A reference image is not available",
        ),
        ArtifactError::Forbidden | ArtifactError::Unauthorized => GenerationError::new(
            "reference_image_forbidden",
            "A reference image is not owned by this Principal",
        ),
        ArtifactError::Invalid(message) => GenerationError::new(
            "invalid_reference_image",
            format!("Invalid reference image: {message}"),
        ),
        ArtifactError::Storage(error) => {
            tracing::warn!(%error, "Media generation reference could not be read");
            GenerationError::new(
                "reference_image_unavailable",
                "A reference image could not be read",
            )
        }
    }
}

pub(super) fn output_storage_error(error: ArtifactError) -> GenerationError {
    tracing::warn!(%error, "Generated image could not be stored");
    GenerationError::new(
        "artifact_storage_failed",
        "The generated image could not be stored",
    )
}

pub(super) fn vendor_route_error(
    error: anyhow::Error,
    cancellation: &CancellationToken,
    deadline: Instant,
    secrets: Option<&crate::interaction_observation::ProtectedSecrets>,
) -> GenerationError {
    match error.downcast_ref::<stravia_vendor_runtime::RuntimeError>() {
        Some(stravia_vendor_runtime::RuntimeError::Cancelled)
        | Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: stravia_vendor_sdk::ErrorKind::Cancelled,
            ..
        }) => GenerationError::new("cancelled", "Media generation was cancelled"),
        Some(stravia_vendor_runtime::RuntimeError::DeadlineExceeded)
        | Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: stravia_vendor_sdk::ErrorKind::DeadlineExceeded,
            ..
        }) => deadline_error(),
        _ if cancellation.is_cancelled() || Instant::now() >= deadline => interruption(deadline),
        Some(stravia_vendor_runtime::RuntimeError::Plugin {
            kind: kind @ stravia_vendor_sdk::ErrorKind::Upstream(_),
            diagnostic_message,
            upstream_status,
            ..
        }) if !matches!(upstream_status, Some(401 | 403))
            && !matches!(
                kind.model_error_kind(),
                Some(
                    stravia_runtime_contract::protocol::ir::AiErrorKind::AuthenticationError
                        | stravia_runtime_contract::protocol::ir::AiErrorKind::AuthorizationError
                )
            )
            && !diagnostic_message.trim().is_empty() =>
        {
            let mut message = crate::interaction_observation::redact_text(diagnostic_message);
            if let Some(secrets) = secrets {
                secrets.text(&mut message);
            }
            GenerationError::new("upstream_generation_failed", message)
        }
        _ => {
            if let Some(error) =
                error.downcast_ref::<stravia_runtime_contract::model_turn::ModelTurnError>()
                && let Some(code) = match error.code.as_str() {
                    "reference_image_limit_exceeded" => Some("reference_image_limit_exceeded"),
                    "transparent_background_unsupported" => {
                        Some("transparent_background_unsupported")
                    }
                    _ => None,
                }
            {
                return GenerationError::new(code, error.message.clone());
            }
            GenerationError::new(
                "upstream_generation_failed",
                "Upstream image generation failed",
            )
        }
    }
}

pub(super) fn publication_error(
    _error: anyhow::Error,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> GenerationError {
    if cancellation.is_cancelled() || Instant::now() >= deadline {
        interruption(deadline)
    } else {
        GenerationError::new(
            "generation_result_expired",
            "The generated image can no longer be published",
        )
    }
}

pub(super) fn check_execution(
    cancellation: &CancellationToken,
    deadline: Instant,
) -> Result<(), GenerationError> {
    if cancellation.is_cancelled() {
        return Err(interruption(deadline));
    }
    if Instant::now() >= deadline {
        return Err(deadline_error());
    }
    Ok(())
}

pub(super) fn interruption(deadline: Instant) -> GenerationError {
    if Instant::now() >= deadline {
        deadline_error()
    } else {
        GenerationError::new("cancelled", "Media generation was cancelled")
    }
}

pub(super) fn deadline_error() -> GenerationError {
    GenerationError::new("deadline_exceeded", "Media generation deadline exceeded")
}
