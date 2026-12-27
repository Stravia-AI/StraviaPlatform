use crate::agent::AgentRunner;
use crate::agent::LocalArtifactStore;
use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use stravia_media::MediaUnderstandingService;
use stravia_media::host::{
    MediaAgentHost, MediaArtifactHost, MediaAuthorizationError, MediaHost, MediaRoute,
    MediaRuntime, MediaTarget,
};
use stravia_media::store::{MediaMappings, MediaStoreError};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::agent::AgentDefinitionId;
use stravia_runtime_contract::agent::AgentEventStream;
use stravia_runtime_contract::agent::AgentInput;
use stravia_runtime_contract::agent::AgentRunError;
use stravia_runtime_contract::agent::AgentTurnId;
use stravia_runtime_contract::artifact::ArtifactError;
use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::artifact::ArtifactReader;
use stravia_runtime_contract::artifact::ArtifactRef;
use stravia_runtime_contract::artifact::ArtifactStore;

pub(crate) mod image_compression;
pub(crate) mod ingest;
pub(crate) mod inline_registry;
pub mod stt_bridge;

/// 在阻塞任务内校验自定义背景，沿用 WebUI 的单边和总像素预算，拒绝损坏或格式不符的图片。
pub fn valid_raster_image(bytes: &[u8], mime: &str) -> bool {
    use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

    let Some(format) = ImageFormat::from_mime_type(mime) else {
        return false;
    };
    let mut reader = ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let Ok(decoder) = reader.into_decoder() else {
        return false;
    };
    let (width, height) = decoder.dimensions();
    width.max(height) <= 12_000
        && u64::from(width) * u64::from(height) <= 40_000_000
        && DynamicImage::from_decoder(decoder).is_ok()
}

/// Match an image MIME type for both attachment hints and StraviaRead routing.
pub(crate) fn image_mime(mime: &str) -> bool {
    mime.trim_start()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
}

/// Match the audio branch used by Media Understanding when resolving artifacts.
pub(crate) fn audio_mime(mime: &str) -> bool {
    stravia_media::MediaKind::of_mime(mime) == stravia_media::MediaKind::Audio
}

pub(crate) struct AgentHost(pub AgentRunner);
#[async_trait]
impl MediaAgentHost for AgentHost {
    async fn definition_model_with_thinking_level(
        &self,
        id: &AgentDefinitionId,
    ) -> Option<(String, stravia_runtime_contract::thinking::ThinkingLevel)> {
        self.0.definition_model_with_thinking_level(id).await
    }
    async fn definition_model_with_thinking_level_for_principal(
        &self,
        principal: &Principal,
        id: &AgentDefinitionId,
    ) -> Option<(String, stravia_runtime_contract::thinking::ThinkingLevel)> {
        self.0
            .definition_model_with_thinking_level_for_principal(principal, id)
            .await
    }
    async fn parent_artifact_ids(
        &self,
        principal: &Principal,
        parent: &AgentTurnId,
        definition: &AgentDefinitionId,
    ) -> Result<Vec<ArtifactId>, AgentRunError> {
        self.0
            .parent_artifact_ids(principal, parent, definition)
            .await
    }
    async fn parent_definitions(
        &self,
        principal: &Principal,
        parents: &[AgentTurnId],
    ) -> Result<Vec<(AgentTurnId, AgentDefinitionId)>, AgentRunError> {
        self.0.parent_definitions(principal, parents).await
    }
    fn run(&self, input: AgentInput) -> AgentEventStream {
        self.0.run(input)
    }
}

pub(crate) struct SqliteMediaMappings(pub sqlx::SqlitePool);

#[async_trait]
impl MediaMappings for SqliteMediaMappings {
    async fn publish(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
        target: &str,
    ) -> Result<bool, MediaStoreError> {
        let storage_error = |error: sqlx::Error| MediaStoreError::Storage(error.to_string());
        let mut connection = self.0.begin_write().await.map_err(storage_error)?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO media_derivatives (principal, source_artifact_id, profile_key, derivative_artifact_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(principal)
        .bind(source)
        .bind(profile)
        .bind(target)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut *connection)
        .await
        .map_err(storage_error)?;
        connection.commit().await.map_err(storage_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn lookup(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
    ) -> Result<Option<String>, MediaStoreError> {
        sqlx::query_scalar(
            "SELECT derivative_artifact_id FROM media_derivatives WHERE principal = ? AND source_artifact_id = ? AND profile_key = ?",
        )
        .bind(principal)
        .bind(source)
        .bind(profile)
        .fetch_optional(&self.0)
        .await
        .map_err(|error| MediaStoreError::Storage(error.to_string()))
    }
}

pub(crate) struct ArtifactHost(pub Arc<LocalArtifactStore>);
#[async_trait]
impl MediaArtifactHost for ArtifactHost {
    async fn create_ready_bytes(
        &self,
        principal: &Principal,
        mime_type: &str,
        bytes: Bytes,
        retention: Duration,
    ) -> Result<ArtifactRef, ArtifactError> {
        self.0
            .ingest(
                principal,
                mime_type,
                Some(bytes.len() as u64),
                stravia_runtime_contract::artifact::bytes_stream(bytes),
                retention,
            )
            .await
    }
    async fn open(
        &self,
        principal: &Principal,
        id: &ArtifactId,
    ) -> Result<ArtifactReader, ArtifactError> {
        self.0.open(principal, id).await
    }
    async fn extend_retention(
        &self,
        principal: &Principal,
        ids: &[ArtifactId],
        retention: Duration,
    ) -> Result<(), ArtifactError> {
        self.0.extend_retention(principal, ids, retention).await
    }
}

struct GatewayHost(crate::Gateway);
#[async_trait]
impl MediaHost for GatewayHost {
    async fn service(&self) -> Option<MediaUnderstandingService> {
        self.0.media_understanding.read().await.clone()
    }
    async fn match_route(
        &self,
        principal: &Principal,
        model: &str,
    ) -> Result<Option<MediaRoute>, MediaAuthorizationError> {
        let route = self.0.model_cache.load().match_model(model).cloned();
        let Some(route) = route else {
            return Ok(None);
        };
        crate::proxy::security::Security::new(self.0.storage.auth())
            .authorize_principal_model(principal, &route)
            .await
            .map_err(|error| MediaAuthorizationError {
                status: error.http_status().as_u16(),
                code: error.stable_code().into(),
                message: error.message(),
            })?;
        if route.purpose.is_none() {
            return Err(MediaAuthorizationError {
                status: 503,
                code: "route_purpose_unconfigured".into(),
                message: format!(
                    "Route {} has no configured purpose; select and save a purpose to reconfigure this Route",
                    route.model_id
                ),
            });
        }
        Ok(Some(route_metadata(&self.0, &route).await))
    }
    async fn active_route(&self, id: &str) -> Option<MediaRoute> {
        let Ok(routes) = self.0.storage.routes().list_active().await else {
            tracing::warn!("Media Understanding route lookup failed");
            return None;
        };
        Some(route_metadata(&self.0, active_model(&routes, id)?).await)
    }
    async fn audio_config(&self) -> stravia_media::host::SttBridgeAudioConfig {
        match stt_bridge::load_audio_config(&self.0.storage).await {
            Ok(cfg) => cfg.into(),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to load global audio understanding config; falling back to default"
                );
                stravia_media::admin::AudioUnderstandingConfig::default().into()
            }
        }
    }
    async fn audio_config_for_principal(
        &self,
        principal: &Principal,
    ) -> stravia_media::host::SttBridgeAudioConfig {
        match self
            .0
            .effective_project_config()
            .resolve_audio_config_for_principal(principal)
            .await
        {
            Ok(cfg) => cfg.into(),
            Err(error) => {
                tracing::warn!(
                    api_key_id = principal.api_key_id(),
                    %error,
                    "failed to resolve effective audio understanding config; falling back to default"
                );
                stravia_media::admin::AudioUnderstandingConfig::default().into()
            }
        }
    }
    async fn authorize_capability(&self, principal: &Principal) -> bool {
        self.0
            .authorize_capability(
                principal,
                crate::policy::PolicyCapability::MediaUnderstanding,
            )
            .await
            .is_ok()
    }
    async fn transparent_injection_enabled(&self, principal: &Principal) -> bool {
        crate::proxy::security::Security::new(self.0.storage.auth())
            .authorize_transparent_injections(principal)
            .await
            .is_ok_and(|injections| injections.enabled)
    }
    async fn fetch_public_file(
        &self,
        url: &str,
        cancellation: &stravia_runtime_contract::CancellationToken,
    ) -> Result<(String, Bytes), stravia_media::ingest::MediaBridgeError> {
        let resolver = self
            .0
            .web_access()
            .resolve_fetch_proxy()
            .await
            .map_err(|message| stravia_media::ingest::MediaBridgeError {
                code: "proxy_unavailable".into(),
                message,
            })?;
        crate::media::ingest::fetch_public_file_with_proxy(url, cancellation, resolver.as_ref())
            .await
    }
}

fn active_model<'a>(
    routes: &'a [crate::db::models::RouteConfig],
    id: &str,
) -> Option<&'a crate::db::models::RouteConfig> {
    routes
        .iter()
        .find(|route| route.id == id || route.model_id == id)
}

/// 准入需要区分模型未配置和读取失败；主模型与可选转写模型共用一次活跃路由查询。
pub(crate) async fn cli_media_available(
    gateway: &crate::Gateway,
    project: &crate::storage::traits::ProjectAccessRecord,
    kind: stravia_media::MediaKind,
) -> anyhow::Result<bool> {
    use stravia_media::platform::{UnderstandingRoute, model_is_stt_eligible};
    let (config, audio) = gateway
        .effective_project_config()
        .cli_media_config(project, kind)
        .await?;
    let Some(id) = config
        .model_id
        .filter(|_| config.enabled && config.thinking_level.is_some())
    else {
        return Ok(false);
    };
    let routes = gateway.storage.routes().list_active().await?;
    let Some(route) = active_model(&routes, &id) else {
        return Ok(false);
    };
    let model = load_route_metadata(gateway, route).await.complete()?;
    match UnderstandingRoute::check(&model, kind, &audio.into()) {
        UnderstandingRoute::Unavailable => Ok(false),
        UnderstandingRoute::Ready => Ok(true),
        UnderstandingRoute::NeedsStt(id) => {
            let Some(route) = active_model(&routes, id) else {
                return Ok(false);
            };
            Ok(model_is_stt_eligible(
                &load_route_metadata(gateway, route).await.complete()?,
            ))
        }
    }
}

// 旧的模型目录允许跳过无法读取的 Target；执行准入必须得到完整结果。
struct LoadedRoute {
    route: MediaRoute,
    failure: Option<anyhow::Error>,
}

impl LoadedRoute {
    fn complete(self) -> anyhow::Result<MediaRoute> {
        match self.failure {
            Some(error) => Err(error),
            None => Ok(self.route),
        }
    }
}

pub(crate) async fn route_metadata(
    gateway: &crate::Gateway,
    route: &crate::db::models::RouteConfig,
) -> MediaRoute {
    let loaded = load_route_metadata(gateway, route).await;
    if loaded.failure.is_some() {
        tracing::warn!("Media Understanding target metadata unavailable");
    }
    loaded.route
}

async fn load_route_metadata(
    gateway: &crate::Gateway,
    route: &crate::db::models::RouteConfig,
) -> LoadedRoute {
    let mut failure = None;
    let mut targets = Vec::with_capacity(route.targets.len());
    for target in route.targets.iter().filter(|target| target.enabled) {
        if let Some((provider_id, model)) = target.destination.as_provider() {
            let metadata = gateway
                .storage
                .provider_models()
                .find(provider_id.as_str(), model.as_str())
                .await
                .unwrap_or_else(|error| {
                    failure = Some(error);
                    None
                })
                .map(|record| record.metadata);
            if let Some(modality) = route.purpose
                && !metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.supports_route_purpose(modality))
            {
                continue;
            }
            targets.push(MediaTarget {
                provider_id: provider_id.clone().into(),
                model: model.clone().into(),
                input_modalities: metadata
                    .as_ref()
                    .map(|metadata| metadata.effective_modalities().input.clone())
                    .unwrap_or_default(),
            });
        } else if let Some((worker_id, _engine_id, model_id)) = target.destination.as_worker()
            && route.purpose == Some(crate::db::models::RoutePurpose::AudioTranscription)
        {
            targets.push(MediaTarget {
                provider_id: format!("worker:{worker_id}"),
                model: model_id.clone().into(),
                input_modalities: vec!["audio".into()],
            });
        }
    }
    let route = MediaRoute {
        id: route.id.clone().into(),
        is_enabled: route.is_enabled,
        text_output: route.purpose == Some(crate::db::models::RoutePurpose::Inference),
        audio_transcription: route.purpose
            == Some(crate::db::models::RoutePurpose::AudioTranscription),
        targets,
    };
    LoadedRoute { route, failure }
}

pub(crate) fn runtime(gateway: &crate::Gateway) -> MediaRuntime {
    MediaRuntime {
        host: Arc::new(GatewayHost(gateway.clone())),
        media_derivatives: gateway.media_derivatives.clone(),
        media_run_snapshots: gateway.media_run_snapshots.clone(),
    }
}
pub(crate) fn planning_hook(
    gateway: &crate::Gateway,
) -> Arc<dyn stravia_runtime_contract::hook::Hook> {
    stravia_media::planning_hook(&runtime(gateway))
}
pub(crate) async fn model_is_image_capable(
    gateway: &crate::Gateway,
    model: &crate::db::models::RouteConfig,
) -> bool {
    stravia_media::platform::model_is_image_capable(&route_metadata(gateway, model).await)
}
#[cfg(test)]
mod ingest_tests;
#[cfg(test)]
mod preprocessor_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod stt_bridge_tests;
#[cfg(test)]
mod validator_tests;
