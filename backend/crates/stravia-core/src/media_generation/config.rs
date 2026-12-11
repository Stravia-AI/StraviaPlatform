use serde::{Deserialize, Serialize};

use super::GenerationError;
use crate::{
    Gateway,
    db::{
        identity::TargetDestination,
        models::{RouteConfig, RoutePurpose},
    },
};

pub(crate) const SETTINGS_KEY: &str = "media_generation_config";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaGenerationKind {
    Image,
    Speech,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationConfig {
    #[serde(default)]
    pub image: ImageGenerationConfig,
    #[serde(default)]
    pub speech: SpeechGenerationConfig,
}

impl MediaGenerationConfig {
    pub fn any_enabled(&self) -> bool {
        self.image.enabled || self.speech.enabled
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageGenerationConfig {
    pub enabled: bool,
    pub route_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechGenerationConfig {
    pub enabled: bool,
    pub route_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MediaGenerationValidation {
    pub valid: bool,
    pub code: Option<&'static str>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MediaGenerationValidationView {
    pub image: MediaGenerationValidation,
    pub speech: MediaGenerationValidation,
}

#[derive(Clone, Debug, Serialize)]
pub struct MediaGenerationConfigView {
    pub config: MediaGenerationConfig,
    pub validation: MediaGenerationValidationView,
}

#[derive(Clone, Debug, Serialize)]
pub struct EligibleGenerationRoute {
    pub id: String,
    pub name: Option<String>,
}

/// Private deserialization helper strictly for reading pre-cutover rows in `settings`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyMediaGenerationConfig {
    enabled: bool,
    image: LegacyImageGenerationConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyImageGenerationConfig {
    route_id: Option<String>,
}

pub(crate) async fn load(gateway: &Gateway) -> Result<MediaGenerationConfig, GenerationError> {
    let Some(raw) = gateway.storage.settings().get(SETTINGS_KEY).await? else {
        return Ok(MediaGenerationConfig::default());
    };
    if let Ok(config) = serde_json::from_str::<MediaGenerationConfig>(&raw) {
        return Ok(config);
    }
    if let Ok(legacy) = serde_json::from_str::<LegacyMediaGenerationConfig>(&raw) {
        return Ok(MediaGenerationConfig {
            image: ImageGenerationConfig {
                enabled: legacy.enabled,
                route_id: legacy.image.route_id,
            },
            speech: SpeechGenerationConfig::default(),
        });
    }
    Err(GenerationError::new(
        "media_generation_config_invalid",
        "Media generation configuration could not be read",
    ))
}

pub(crate) async fn validate_image_route(
    gateway: &Gateway,
    route_id: &str,
) -> Result<RouteConfig, GenerationError> {
    let route = gateway
        .storage
        .routes()
        .get(route_id)
        .await?
        .ok_or_else(|| {
            GenerationError::new(
                "media_generation_route_missing",
                "Select an existing image generation Route",
            )
        })?;
    validate_image_targets(gateway, &route).await?;
    Ok(route)
}

pub(crate) async fn validate_speech_route(
    gateway: &Gateway,
    route_id: &str,
) -> Result<RouteConfig, GenerationError> {
    let route = gateway
        .storage
        .routes()
        .get(route_id)
        .await?
        .ok_or_else(|| {
            GenerationError::new(
                "media_generation_route_missing",
                "Select an existing speech generation Route",
            )
        })?;
    validate_speech_targets(gateway, &route).await?;
    Ok(route)
}

async fn validate_image_targets(
    gateway: &Gateway,
    route: &RouteConfig,
) -> Result<(), GenerationError> {
    match route.purpose {
        Some(RoutePurpose::ImageGeneration) => {}
        Some(
            RoutePurpose::Inference
            | RoutePurpose::WebSearch
            | RoutePurpose::AudioSpeech
            | RoutePurpose::AudioTranscription,
        ) => {
            return Err(GenerationError::new(
                "media_generation_route_purpose_mismatch",
                "Select a Route configured for image output",
            ));
        }
        None => {
            return Err(GenerationError::new(
                "route_purpose_unconfigured",
                "Select and save image output to reconfigure this Route",
            ));
        }
    }
    if !route.is_enabled {
        return Err(GenerationError::new(
            "media_generation_route_disabled",
            "Enable the selected image generation Route",
        ));
    }
    if !route.targets.iter().any(|target| target.enabled) {
        return Err(GenerationError::new(
            "media_generation_targets_missing",
            "The selected Route needs an enabled Target",
        ));
    }
    let mut matching = false;
    for target in route.targets.iter().filter(|target| target.enabled) {
        let Some((provider_id, model)) = target.destination.as_provider() else {
            continue;
        };
        if gateway
            .storage
            .provider_models()
            .find(provider_id.as_str(), model.as_str())
            .await?
            .is_some_and(|model| {
                model
                    .metadata
                    .supports_route_purpose(RoutePurpose::ImageGeneration)
            })
        {
            matching = true;
            break;
        }
    }
    if !matching {
        return Err(GenerationError::new(
            "media_generation_targets_purpose_mismatch",
            "The selected Route has no enabled image-output Target; repair the registered model output",
        ));
    }
    gateway
        .validate_vendor_route_capability(route, stravia_vendor_sdk::Capability::MediaImage)
        .await
        .map_err(|_| {
            GenerationError::new(
                "media_generation_target_incompatible",
                "Every enabled Target must select an image-capable Provider Model",
            )
        })
}

async fn validate_speech_targets(
    gateway: &Gateway,
    route: &RouteConfig,
) -> Result<(), GenerationError> {
    match route.purpose {
        Some(RoutePurpose::AudioSpeech) => {}
        Some(
            RoutePurpose::Inference
            | RoutePurpose::WebSearch
            | RoutePurpose::ImageGeneration
            | RoutePurpose::AudioTranscription,
        ) => {
            return Err(GenerationError::new(
                "media_generation_route_purpose_mismatch",
                "Select a Route configured for speech output",
            ));
        }
        None => {
            return Err(GenerationError::new(
                "route_purpose_unconfigured",
                "Select and save speech output to reconfigure this Route",
            ));
        }
    }
    if !route.is_enabled {
        return Err(GenerationError::new(
            "media_generation_route_disabled",
            "Enable the selected speech generation Route",
        ));
    }
    if !route.targets.iter().any(|target| target.enabled) {
        return Err(GenerationError::new(
            "media_generation_targets_missing",
            "The selected Route needs an enabled Target",
        ));
    }
    let mut matching = false;
    for target in route.targets.iter().filter(|target| target.enabled) {
        match &target.destination {
            TargetDestination::WorkerEngine {
                worker_id,
                engine_id,
                model_id,
            } => {
                if gateway
                    .storage
                    .workers()
                    .get_worker_model(worker_id.as_str(), engine_id.as_str(), model_id.as_str())
                    .await?
                    .is_some_and(|model| {
                        model
                            .capabilities
                            .supported_purposes
                            .contains(&stravia_worker_contract::ModelPurposeKind::AudioSpeech)
                    })
                {
                    matching = true;
                    break;
                }
            }
            TargetDestination::Model {
                provider_id,
                model_id,
            } => {
                if gateway
                    .storage
                    .provider_models()
                    .find(provider_id.as_str(), model_id.as_str())
                    .await?
                    .is_some_and(|model| {
                        model
                            .metadata
                            .supports_route_purpose(RoutePurpose::AudioSpeech)
                    })
                {
                    matching = true;
                    break;
                }
            }
        }
    }
    if !matching {
        return Err(GenerationError::new(
            "media_generation_targets_purpose_mismatch",
            "The selected Route has no enabled speech-output Target; repair the registered model output",
        ));
    }
    Ok(())
}

async fn validate_image(
    gateway: &Gateway,
    config: &ImageGenerationConfig,
) -> Result<RouteConfig, GenerationError> {
    let route_id = config
        .route_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            GenerationError::new(
                "media_generation_route_missing",
                "Select an image generation Route",
            )
        })?;
    validate_image_route(gateway, route_id).await
}

async fn validate_speech(
    gateway: &Gateway,
    config: &SpeechGenerationConfig,
) -> Result<RouteConfig, GenerationError> {
    let route_id = config
        .route_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            GenerationError::new(
                "media_generation_route_missing",
                "Select a speech generation Route",
            )
        })?;
    validate_speech_route(gateway, route_id).await
}

fn to_validation(
    result: Result<RouteConfig, GenerationError>,
) -> Result<MediaGenerationValidation, GenerationError> {
    match result {
        Ok(_) => Ok(MediaGenerationValidation {
            valid: true,
            code: None,
            message: None,
        }),
        Err(error) if error.code == "media_generation_unavailable" => Err(error),
        Err(error) => Ok(MediaGenerationValidation {
            valid: false,
            code: Some(error.code),
            message: Some(error.message),
        }),
    }
}

pub(crate) async fn validation_for_image(
    gateway: &Gateway,
    config: &ImageGenerationConfig,
) -> Result<MediaGenerationValidation, GenerationError> {
    to_validation(validate_image(gateway, config).await)
}

pub(crate) async fn validation_for_speech(
    gateway: &Gateway,
    config: &SpeechGenerationConfig,
) -> Result<MediaGenerationValidation, GenerationError> {
    to_validation(validate_speech(gateway, config).await)
}

pub(crate) async fn validate_image_override(
    gateway: &Gateway,
    previous: Option<&ImageGenerationConfig>,
    config: &ImageGenerationConfig,
) -> Result<(), GenerationError> {
    let disabling =
        !config.enabled && previous.is_some_and(|prev| prev.route_id == config.route_id);
    if !disabling && (config.enabled || config.route_id.is_some()) {
        validate_image(gateway, config).await?;
    }
    Ok(())
}

pub(crate) async fn validate_speech_override(
    gateway: &Gateway,
    previous: Option<&SpeechGenerationConfig>,
    config: &SpeechGenerationConfig,
) -> Result<(), GenerationError> {
    let disabling =
        !config.enabled && previous.is_some_and(|prev| prev.route_id == config.route_id);
    if !disabling && (config.enabled || config.route_id.is_some()) {
        validate_speech(gateway, config).await?;
    }
    Ok(())
}

pub(crate) async fn view(
    gateway: &Gateway,
    config: MediaGenerationConfig,
) -> Result<MediaGenerationConfigView, GenerationError> {
    let image = validation_for_image(gateway, &config.image).await?;
    let speech = validation_for_speech(gateway, &config.speech).await?;
    Ok(MediaGenerationConfigView {
        config,
        validation: MediaGenerationValidationView { image, speech },
    })
}

pub(crate) async fn save(
    gateway: &Gateway,
    config: MediaGenerationConfig,
) -> Result<MediaGenerationConfigView, GenerationError> {
    let _mutation = gateway.route_media_mutation.lock().await;
    let previous = load(gateway).await?;
    // 配置失效不能阻止关闭对应子能力；保留原绑定供管理员修复，不接受新无效绑定。
    let image_disabling = !config.image.enabled && previous.image.route_id == config.image.route_id;
    if !image_disabling && (config.image.enabled || config.image.route_id.is_some()) {
        validate_image(gateway, &config.image).await?;
    }
    let speech_disabling =
        !config.speech.enabled && previous.speech.route_id == config.speech.route_id;
    if !speech_disabling && (config.speech.enabled || config.speech.route_id.is_some()) {
        validate_speech(gateway, &config.speech).await?;
    }
    let value = serde_json::to_string(&config).map_err(anyhow::Error::from)?;
    gateway.storage.settings().set(SETTINGS_KEY, &value).await?;
    view(gateway, config).await
}

pub(crate) async fn eligible_routes(
    gateway: &Gateway,
    kind: MediaGenerationKind,
) -> Result<Vec<EligibleGenerationRoute>, GenerationError> {
    let mut result = Vec::new();
    for route in gateway.storage.routes().list().await? {
        let valid = match kind {
            MediaGenerationKind::Image => validate_image_targets(gateway, &route).await,
            MediaGenerationKind::Speech => validate_speech_targets(gateway, &route).await,
        };
        match valid {
            Ok(()) => result.push(EligibleGenerationRoute {
                id: route.model_id.into(),
                name: route.display_name,
            }),
            Err(error) if error.code == "media_generation_unavailable" => return Err(error),
            Err(_) => {}
        }
    }
    Ok(result)
}

pub(crate) async fn validated_image_route_for_principal(
    gateway: &Gateway,
    principal: &stravia_runtime_contract::Principal,
) -> Result<RouteConfig, GenerationError> {
    let config = gateway
        .effective_project_config()
        .resolve_media_generation_for_principal(principal)
        .await?;
    if !config.image.enabled {
        return Err(GenerationError::new(
            "media_generation_disabled",
            "Image generation is disabled",
        ));
    }
    validate_image(gateway, &config.image).await
}

pub(crate) async fn validated_speech_route_for_principal(
    gateway: &Gateway,
    principal: &stravia_runtime_contract::Principal,
) -> Result<RouteConfig, GenerationError> {
    let config = gateway
        .effective_project_config()
        .resolve_media_generation_for_principal(principal)
        .await?;
    if !config.speech.enabled {
        return Err(GenerationError::new(
            "media_generation_disabled",
            "Speech generation is disabled",
        ));
    }
    validate_speech(gateway, &config.speech).await
}
