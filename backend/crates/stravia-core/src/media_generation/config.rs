use crate::storage::VersionedSetting;
use serde::{Deserialize, Serialize};

use super::GenerationError;
use crate::{
    Gateway,
    db::{
        identity::TargetDestination,
        models::{RouteConfig, RoutePurpose},
    },
};

pub const SETTINGS_KEY: &str = "media_generation_config";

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

    /// 生成和已交接结果的读取共用类型开关，不代表模型当前可执行。
    pub(crate) fn enabled(&self, kind: MediaGenerationKind) -> bool {
        match kind {
            MediaGenerationKind::Image => self.image.enabled,
            MediaGenerationKind::Speech => self.speech.enabled,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
/// Enables image generation; the available models are derived from authorized Routes.
pub struct ImageGenerationConfig {
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
/// Enables speech generation; the available models are derived from authorized Routes.
pub struct SpeechGenerationConfig {
    pub enabled: bool,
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
    pub revision: u64,
    pub config: MediaGenerationConfig,
    pub validation: MediaGenerationValidationView,
}

#[derive(Clone, Debug, Serialize)]
pub struct EligibleGenerationRoute {
    pub id: String,
    pub name: Option<String>,
}

pub async fn load(gateway: &Gateway) -> Result<MediaGenerationConfig, GenerationError> {
    Ok(decode(gateway.media_admin_setting(SETTINGS_KEY).await?.as_deref())?.value)
}
pub async fn admin_view(gateway: &Gateway) -> Result<MediaGenerationConfigView, GenerationError> {
    let current = decode(gateway.media_admin_setting(SETTINGS_KEY).await?.as_deref())?;
    view(gateway, current.value, current.revision).await
}
fn decode(raw: Option<&str>) -> Result<VersionedSetting<MediaGenerationConfig>, GenerationError> {
    VersionedSetting::read(raw).map_err(|_| {
        GenerationError::new(
            "media_generation_config_invalid",
            "Media generation configuration could not be read",
        )
    })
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
            | RoutePurpose::AudioTranscription
            | RoutePurpose::Embedding
            | RoutePurpose::Rerank,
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
    // 目录资格按路由隔离：损坏的单行规格不能授予工具资格，也不能拖垮其他路由。
    // 存储不可用等基础设施错误仍须向上传播。
    let lookup_error = |error: anyhow::Error| {
        if error.is::<serde_json::Error>() {
            tracing::warn!(route = %route.model_id, "Invalid image target metadata");
            GenerationError::new(
                "media_generation_target_incompatible",
                "Invalid image target metadata",
            )
        } else {
            GenerationError::from(error)
        }
    };
    let mut matching = false;
    for target in route.targets.iter().filter(|target| target.enabled) {
        let Some((provider_id, model)) = target.destination.as_provider() else {
            continue;
        };
        if gateway
            .storage
            .provider_models()
            .find(provider_id.as_str(), model.as_str())
            .await
            .map_err(lookup_error)?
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
    if !gateway
        .vendor_route_eligible(route, stravia_vendor_sdk::Capability::MediaImage, None)
        .await
        .map_err(lookup_error)?
    {
        return Err(GenerationError::new(
            "media_generation_target_incompatible",
            "Every enabled Target must select an image-capable Provider Model",
        ));
    }
    Ok(())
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
            | RoutePurpose::AudioTranscription
            | RoutePurpose::Embedding
            | RoutePurpose::Rerank,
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

fn candidate_validation(available: bool) -> MediaGenerationValidation {
    MediaGenerationValidation {
        valid: available,
        code: (!available).then_some("media_generation_no_eligible_routes"),
        message: (!available).then(|| "No eligible generation Routes are available".to_owned()),
    }
}

pub(crate) async fn validation_for_image(
    gateway: &Gateway,
    _config: &ImageGenerationConfig,
) -> Result<MediaGenerationValidation, GenerationError> {
    Ok(candidate_validation(
        !eligible_routes(gateway, MediaGenerationKind::Image)
            .await?
            .is_empty(),
    ))
}

pub(crate) async fn validation_for_speech(
    gateway: &Gateway,
    _config: &SpeechGenerationConfig,
) -> Result<MediaGenerationValidation, GenerationError> {
    Ok(candidate_validation(
        !eligible_routes(gateway, MediaGenerationKind::Speech)
            .await?
            .is_empty(),
    ))
}

async fn view(
    gateway: &Gateway,
    config: MediaGenerationConfig,
    revision: u64,
) -> Result<MediaGenerationConfigView, GenerationError> {
    let image = validation_for_image(gateway, &config.image).await?;
    let speech = validation_for_speech(gateway, &config.speech).await?;
    Ok(MediaGenerationConfigView {
        revision,
        config,
        validation: MediaGenerationValidationView { image, speech },
    })
}

pub async fn save(
    gateway: &Gateway,
    config: MediaGenerationConfig,
) -> Result<MediaGenerationConfigView, GenerationError> {
    let current = decode(gateway.media_admin_setting(SETTINGS_KEY).await?.as_deref())?;
    compare_and_save(gateway, config, current.revision).await
}
pub async fn compare_and_save(
    gateway: &Gateway,
    config: MediaGenerationConfig,
    revision: u64,
) -> Result<MediaGenerationConfigView, GenerationError> {
    let settings = gateway.storage.settings();
    let expected = gateway.media_admin_setting(SETTINGS_KEY).await?;
    if decode(expected.as_deref())?.revision != revision {
        return Err(GenerationError::new(
            "CONFIG_CONFLICT",
            "Configuration changed. Reload before saving.",
        ));
    }
    let revision = revision.checked_add(1).ok_or_else(|| {
        GenerationError::new("media_generation_config_invalid", "Invalid revision")
    })?;
    let value = serde_json::to_string(&VersionedSetting {
        revision,
        value: &config,
    })
    .map_err(anyhow::Error::from)?;
    let result = view(gateway, config, revision).await?;
    if !settings
        .compare_and_set(SETTINGS_KEY, expected.as_deref(), &value, None)
        .await?
    {
        return Err(GenerationError::new(
            "CONFIG_CONFLICT",
            "Configuration changed. Reload before saving.",
        ));
    }
    Ok(result)
}

async fn validate_route_targets(
    gateway: &Gateway,
    kind: MediaGenerationKind,
    route: &RouteConfig,
) -> Result<(), GenerationError> {
    match kind {
        MediaGenerationKind::Image => validate_image_targets(gateway, route).await,
        MediaGenerationKind::Speech => validate_speech_targets(gateway, route).await,
    }
}

pub async fn eligible_routes(
    gateway: &Gateway,
    kind: MediaGenerationKind,
) -> Result<Vec<EligibleGenerationRoute>, GenerationError> {
    eligible_routes_in_scope(gateway, kind, |_| true).await
}

/// 图片直连不依赖生成工具的启用状态，先按项目范围过滤，再执行相同的 Target 资格检查。
pub async fn eligible_routes_in_scope(
    gateway: &Gateway,
    kind: MediaGenerationKind,
    allows: impl Fn(&str) -> bool,
) -> Result<Vec<EligibleGenerationRoute>, GenerationError> {
    let mut result = Vec::new();
    for route in gateway.storage.routes().list().await? {
        if !allows(route.id.as_str()) {
            continue;
        }
        match validate_route_targets(gateway, kind, &route).await {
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

pub(crate) async fn catalog_image_tools(
    gateway: &Gateway,
    access: &crate::proxy::security::ModelCatalogAccess,
    routes: &[RouteConfig],
    specs: &crate::admin_seam::RouteModelSpecs,
) -> anyhow::Result<std::collections::HashSet<String>> {
    let mut tools = std::collections::HashSet::new();
    if routes
        .iter()
        .any(|route| route.purpose == Some(RoutePurpose::ImageGeneration))
        && gateway
            .effective_project_config()
            .resolve_media_generation(&access.project_id)
            .await?
            .image
            .enabled
    {
        for route in routes {
            if route.purpose == Some(RoutePurpose::ImageGeneration)
                && gateway
                    .vendor_route_eligible(
                        route,
                        stravia_vendor_sdk::Capability::MediaImage,
                        Some(specs),
                    )
                    .await?
            {
                tools.insert(route.model_id.to_string());
            }
        }
    }
    Ok(tools)
}

/// 按项目媒体生成图片开关及当前 Key 授权范围返回可用于 omp 的生图 Route 清单。
/// 项目关闭图片生成时返回 `Ok(None)`；启用时返回按显示名与 ID 排序的可用路由列表。
pub async fn eligible_image_routes_for_access(
    gateway: &Gateway,
    access: &crate::proxy::security::ModelCatalogAccess,
) -> anyhow::Result<Option<Vec<EligibleGenerationRoute>>> {
    let media = gateway
        .effective_project_config()
        .resolve_media_generation(&access.project_id)
        .await
        .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
    if !media.image.enabled {
        return Ok(None);
    }
    let mut images =
        eligible_routes_in_scope(gateway, MediaGenerationKind::Image, |id| access.allows(id))
            .await?;
    images.sort_by(|a, b| {
        a.name
            .as_ref()
            .unwrap_or(&a.id)
            .cmp(b.name.as_ref().unwrap_or(&b.id))
            .then(a.id.cmp(&b.id))
    });
    Ok(Some(images))
}

/// A single principal-scoped snapshot drives the tool's description and schema.
#[derive(Default)]
pub(crate) struct AvailableGenerationModels {
    pub image: Vec<String>,
    pub speech: Vec<String>,
}

impl AvailableGenerationModels {
    pub fn is_empty(&self) -> bool {
        self.image.is_empty() && self.speech.is_empty()
    }
}

pub(crate) async fn available_models(
    gateway: &Gateway,
    principal: &stravia_runtime_contract::Principal,
    config: &MediaGenerationConfig,
) -> Result<AvailableGenerationModels, GenerationError> {
    let mut models = AvailableGenerationModels::default();
    if !config.any_enabled() {
        return Ok(models);
    }
    let visible = crate::proxy::security::Security::new(gateway.storage.auth())
        .visible_models_for_principal(principal)
        .await
        .map_err(|error| GenerationError::new("authorization_failed", error.to_string()))?;
    for route in gateway.storage.routes().list().await? {
        if !route.is_enabled || !visible.allows(route.id.as_str()) {
            continue;
        }
        let destination = match route.purpose {
            Some(RoutePurpose::ImageGeneration) if config.image.enabled => &mut models.image,
            Some(RoutePurpose::AudioSpeech) if config.speech.enabled => &mut models.speech,
            _ => continue,
        };
        let kind = if route.purpose == Some(RoutePurpose::ImageGeneration) {
            MediaGenerationKind::Image
        } else {
            MediaGenerationKind::Speech
        };
        match validate_route_targets(gateway, kind, &route).await {
            Ok(()) => destination.push(route.model_id.into()),
            Err(error) if error.code == "media_generation_unavailable" => return Err(error),
            Err(_) => {}
        }
    }
    Ok(models)
}

pub(crate) async fn validated_route_for_principal(
    gateway: &Gateway,
    principal: &stravia_runtime_contract::Principal,
    kind: MediaGenerationKind,
    model: &str,
) -> Result<RouteConfig, GenerationError> {
    let config = gateway
        .effective_project_config()
        .resolve_media_generation_for_principal(principal)
        .await?;
    if !config.enabled(kind) {
        return Err(GenerationError::new(
            "media_generation_disabled",
            "Media generation is disabled",
        ));
    }
    let route = gateway.storage.routes().get(model).await?.ok_or_else(|| {
        GenerationError::new(
            "media_generation_route_missing",
            "Select an existing generation Route ID",
        )
    })?;
    crate::proxy::security::Security::new(gateway.storage.auth())
        .authorize_principal_model(principal, &route)
        .await
        .map_err(|error| GenerationError::new("authorization_failed", error.to_string()))?;
    validate_route_targets(gateway, kind, &route).await?;
    Ok(route)
}
