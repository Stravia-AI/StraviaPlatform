use serde::{Deserialize, Serialize};

use stravia_runtime_contract::agent::AgentDefinitionConfig;

use stravia_runtime_contract::thinking::ThinkingLevel;

use crate::types::MediaKind;
use async_trait::async_trait;
use std::sync::Arc;

/// Audio understanding execution mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioUnderstandingMode {
    #[default]
    NativeInference,
    SttBridge,
}

/// Persisted audio-specific settings stored alongside the `audio-understanding`
/// Agent Definition config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioUnderstandingConfig {
    #[serde(default)]
    pub mode: AudioUnderstandingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_route_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_audio_duration_sec: Option<u32>,
}

impl From<AudioUnderstandingConfig> for crate::host::SttBridgeAudioConfig {
    fn from(value: AudioUnderstandingConfig) -> Self {
        Self {
            mode: value.mode,
            stt_route_id: value.stt_route_id,
            default_language: value.default_language,
            default_prompt: value.default_prompt,
            max_audio_duration_sec: value.max_audio_duration_sec,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaUnderstandingConfigUpdate {
    pub enabled: bool,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub mode: Option<AudioUnderstandingMode>,
    #[serde(default)]
    pub stt_route_id: Option<String>,
    #[serde(default)]
    pub default_language: Option<String>,
    #[serde(default)]
    pub default_prompt: Option<String>,
    #[serde(default)]
    pub max_audio_duration_sec: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaUnderstandingState {
    Disabled,
    Unavailable,
    Available,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EligibleMediaModel {
    pub id: String,
    pub model_id: String,
    pub display_name: String,
    pub supported_thinking_levels: Vec<ThinkingLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EligibleSttRoute {
    pub id: String,
    pub model_id: String,
    pub display_name: String,
}

/// 单个模态（图片/音频）的配置与有效状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MediaUnderstandingKindView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub enabled: bool,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub state: MediaUnderstandingState,
    pub eligible_models: Vec<EligibleMediaModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<AudioUnderstandingMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_route_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_audio_duration_sec: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible_stt_routes: Option<Vec<EligibleSttRoute>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible_text_models: Option<Vec<EligibleMediaModel>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MediaUnderstandingConfigView {
    pub image: MediaUnderstandingKindView,
    pub audio: MediaUnderstandingKindView,
}

#[derive(Debug, Clone, thiserror::Error, Serialize)]
#[error("{message}")]
pub struct MediaUnderstandingConfigError {
    pub code: &'static str,
    pub message: String,
}

impl MediaUnderstandingConfigError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl MediaAdmin {
    pub fn new(host: Arc<dyn MediaAdminHost>) -> Self {
        Self { host }
    }
    pub async fn get_media_understanding_config(
        &self,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        let models = self.host.models().await.map_err(|_| config_unavailable())?;
        Ok(MediaUnderstandingConfigView {
            image: self.kind_view(MediaKind::Image, &models).await?,
            audio: self.kind_view(MediaKind::Audio, &models).await?,
        })
    }

    pub async fn kind_view_for(
        &self,
        kind: MediaKind,
        record: AgentDefinitionConfig,
        audio_cfg: Option<AudioUnderstandingConfig>,
    ) -> Result<MediaUnderstandingKindView, MediaUnderstandingConfigError> {
        let models = self.host.models().await.map_err(|_| config_unavailable())?;
        Ok(self.build_kind_view(kind, record, audio_cfg, &models))
    }

    async fn kind_view(
        &self,
        kind: MediaKind,
        models: &[MediaAdminModel],
    ) -> Result<MediaUnderstandingKindView, MediaUnderstandingConfigError> {
        let snapshot = self
            .host
            .snapshot(kind)
            .await
            .map_err(|_| config_unavailable())?;
        let mut result = self.build_kind_view(kind, snapshot.config, Some(snapshot.audio), models);
        result.revision = Some(snapshot.revision);
        Ok(result)
    }

    fn build_kind_view(
        &self,
        kind: MediaKind,
        record: AgentDefinitionConfig,
        audio_cfg: Option<AudioUnderstandingConfig>,
        models: &[MediaAdminModel],
    ) -> MediaUnderstandingKindView {
        let eligible_models = eligible_models(kind, models);
        if kind == MediaKind::Audio {
            let audio_cfg = audio_cfg.unwrap_or_default();
            let eligible_stt = eligible_stt_routes(models);
            let eligible_text = eligible_text_models(models);
            let state = if !record.enabled {
                MediaUnderstandingState::Disabled
            } else if !self.host.storage_available() {
                MediaUnderstandingState::Unavailable
            } else {
                match audio_cfg.mode {
                    AudioUnderstandingMode::NativeInference => {
                        if record.model_id.as_ref().is_some_and(|id| {
                            eligible_models.iter().any(|model| {
                                &model.id == id
                                    && record.thinking_level.is_some_and(|level| {
                                        model.supported_thinking_levels.contains(&level)
                                    })
                            })
                        }) {
                            MediaUnderstandingState::Available
                        } else {
                            MediaUnderstandingState::Unavailable
                        }
                    }
                    AudioUnderstandingMode::SttBridge => {
                        let stt_ok = audio_cfg
                            .stt_route_id
                            .as_ref()
                            .is_some_and(|id| eligible_stt.iter().any(|r| &r.id == id));
                        let inference_ok = record.model_id.as_ref().is_some_and(|id| {
                            eligible_text.iter().any(|model| {
                                &model.id == id
                                    && record.thinking_level.is_some_and(|level| {
                                        model.supported_thinking_levels.contains(&level)
                                    })
                            })
                        });
                        if stt_ok && inference_ok {
                            MediaUnderstandingState::Available
                        } else {
                            MediaUnderstandingState::Unavailable
                        }
                    }
                }
            };
            return MediaUnderstandingKindView {
                revision: None,
                enabled: record.enabled,
                model_id: record.model_id,
                thinking_level: record.thinking_level,
                state,
                eligible_models,
                mode: Some(audio_cfg.mode),
                stt_route_id: audio_cfg.stt_route_id,
                default_language: audio_cfg.default_language,
                default_prompt: audio_cfg.default_prompt,
                max_audio_duration_sec: audio_cfg.max_audio_duration_sec,
                eligible_stt_routes: Some(eligible_stt),
                eligible_text_models: Some(eligible_text),
            };
        }
        let state = if !record.enabled {
            MediaUnderstandingState::Disabled
        } else if !self.host.storage_available() {
            MediaUnderstandingState::Unavailable
        } else if record.model_id.as_ref().is_some_and(|id| {
            eligible_models.iter().any(|model| {
                &model.id == id
                    && record
                        .thinking_level
                        .is_some_and(|level| model.supported_thinking_levels.contains(&level))
            })
        }) {
            MediaUnderstandingState::Available
        } else {
            MediaUnderstandingState::Unavailable
        };
        MediaUnderstandingKindView {
            revision: None,
            enabled: record.enabled,
            model_id: record.model_id,
            thinking_level: record.thinking_level,
            state,
            eligible_models,
            mode: None,
            stt_route_id: None,
            default_language: None,
            default_prompt: None,
            max_audio_duration_sec: None,
            eligible_stt_routes: None,
            eligible_text_models: None,
        }
    }

    pub async fn validate_media_understanding_update(
        &self,
        kind: MediaKind,
        update: &MediaUnderstandingConfigUpdate,
        fallback_audio_mode: Option<AudioUnderstandingMode>,
    ) -> Result<Option<AudioUnderstandingConfig>, MediaUnderstandingConfigError> {
        self.validate_with_models(kind, update, fallback_audio_mode)
            .await
            .map(|(audio, _)| audio)
    }

    async fn validate_with_models(
        &self,
        kind: MediaKind,
        update: &MediaUnderstandingConfigUpdate,
        fallback_audio_mode: Option<AudioUnderstandingMode>,
    ) -> Result<
        (
            Option<AudioUnderstandingConfig>,
            Option<Vec<MediaAdminModel>>,
        ),
        MediaUnderstandingConfigError,
    > {
        if [
            update.default_prompt.as_deref(),
            update.default_language.as_deref(),
            update.model_id.as_deref(),
            update.stt_route_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|text| text.trim() == "[redacted]")
        {
            return Err(MediaUnderstandingConfigError::new(
                "invalid_input",
                "Replace the hidden value before saving.",
            ));
        }
        if kind == MediaKind::Image && update.mode == Some(AudioUnderstandingMode::SttBridge) {
            return Err(MediaUnderstandingConfigError::new(
                "MEDIA_UNDERSTANDING_MODE_UNSUPPORTED",
                "STT bridge mode is only supported for audio understanding",
            ));
        }
        if update.enabled && !self.host.storage_available() {
            return Err(MediaUnderstandingConfigError::new(
                "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE",
                "Media Understanding runtime storage is unavailable",
            ));
        }

        let effective_audio_cfg = if kind == MediaKind::Audio {
            let mode = match update.mode {
                Some(mode) => mode,
                None => match fallback_audio_mode {
                    Some(mode) => mode,
                    None => {
                        self.host
                            .snapshot(kind)
                            .await
                            .map_err(|_| config_unavailable())?
                            .audio
                            .mode
                    }
                },
            };
            let normalize_opt =
                |opt: Option<String>| opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            Some(AudioUnderstandingConfig {
                mode,
                stt_route_id: normalize_opt(update.stt_route_id.clone()),
                default_language: normalize_opt(update.default_language.clone()),
                default_prompt: normalize_opt(update.default_prompt.clone()),
                max_audio_duration_sec: update.max_audio_duration_sec.filter(|&s| s > 0),
            })
        } else {
            None
        };

        let models = if update.enabled {
            let models = self.host.models().await.map_err(|_| config_unavailable())?;
            let is_stt_bridge = effective_audio_cfg
                .as_ref()
                .is_some_and(|cfg| cfg.mode == AudioUnderstandingMode::SttBridge);

            if is_stt_bridge {
                let stt_route_id = effective_audio_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.stt_route_id.as_deref())
                    .ok_or_else(|| {
                        MediaUnderstandingConfigError::new(
                            "MEDIA_UNDERSTANDING_STT_ROUTE_REQUIRED",
                            "Audio Understanding in STT bridge mode requires an audio_transcription Route",
                        )
                    })?;
                if !models.iter().any(|model| {
                    model.view.id == stt_route_id
                        && crate::platform::model_is_stt_eligible(&model.route)
                }) {
                    return Err(MediaUnderstandingConfigError::new(
                        "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE",
                        "The selected STT Route is unavailable or does not have purpose audio_transcription",
                    ));
                }
            }

            let model_id = update.model_id.as_deref().ok_or_else(|| {
                MediaUnderstandingConfigError::new(
                    "MEDIA_UNDERSTANDING_MODEL_REQUIRED",
                    "Media Understanding requires a logical Model",
                )
            })?;
            let model = models
                .iter()
                .find(|model| {
                    model.view.id == model_id
                        && if is_stt_bridge {
                            crate::platform::model_is_text_inference_eligible(&model.route)
                        } else {
                            crate::platform::model_is_eligible(&model.route, kind)
                        }
                })
                .ok_or_else(|| {
                    MediaUnderstandingConfigError::new(
                        "MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE",
                        "The selected Model is unavailable for Media Understanding",
                    )
                })?;
            let thinking_level = update.thinking_level.ok_or_else(|| {
                MediaUnderstandingConfigError::new(
                    "MEDIA_UNDERSTANDING_THINKING_LEVEL_REQUIRED",
                    "Media Understanding requires a Thinking Level",
                )
            })?;
            if !model
                .view
                .supported_thinking_levels
                .contains(&thinking_level)
            {
                return Err(MediaUnderstandingConfigError::new(
                    "MEDIA_UNDERSTANDING_THINKING_LEVEL_UNAVAILABLE",
                    "The selected Thinking Level is unavailable on the selected Model",
                ));
            }
            Some(models)
        } else {
            None
        };
        Ok((effective_audio_cfg, models))
    }

    pub async fn update_media_understanding_config(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        if update.enabled && !self.host.storage_available() {
            return Err(config_unavailable());
        }
        let revision = self
            .host
            .snapshot(kind)
            .await
            .map_err(|_| config_unavailable())?
            .revision;
        self.compare_and_update(kind, update, revision).await
    }
    pub async fn compare_and_update(
        &self,
        kind: MediaKind,
        update: MediaUnderstandingConfigUpdate,
        revision: i64,
    ) -> Result<MediaUnderstandingConfigView, MediaUnderstandingConfigError> {
        let current = self
            .host
            .snapshot(kind)
            .await
            .map_err(|_| config_unavailable())?;
        if current.revision != revision {
            return Err(MediaUnderstandingConfigError::new(
                "CONFIG_CONFLICT",
                "Configuration changed. Reload before saving.",
            ));
        }
        let (effective_audio_cfg, models) = self
            .validate_with_models(kind, &update, Some(current.audio.mode))
            .await?;
        let config = AgentDefinitionConfig {
            enabled: update.enabled,
            model_id: update.model_id,
            thinking_level: update.thinking_level,
        };
        // 先准备另一模态和候选项。CAS 后只能使用这次写入的绑定和存储返回的版本。
        let models = match models {
            Some(models) => models,
            None => self.host.models().await.map_err(|_| config_unavailable())?,
        };
        let other = self
            .kind_view(
                match kind {
                    MediaKind::Image => MediaKind::Audio,
                    MediaKind::Audio => MediaKind::Image,
                },
                &models,
            )
            .await?;
        let matched = self
            .host
            .patch_config(kind, revision, &config, effective_audio_cfg.as_ref())
            .await
            .map_err(|error| match error {
                MediaWriteError::Unavailable => config_unavailable(),
                MediaWriteError::Committed => MediaUnderstandingConfigError::new(
                    "OPERATION_COMMITTED",
                    "Reload media settings.",
                ),
            })?;
        let Some(version) = matched else {
            return Err(MediaUnderstandingConfigError::new(
                "CONFIG_CONFLICT",
                "Configuration changed. Reload before saving.",
            ));
        };
        let mut saved = self.build_kind_view(kind, config, effective_audio_cfg, &models);
        saved.revision = Some(version);
        Ok(match kind {
            MediaKind::Image => MediaUnderstandingConfigView {
                image: saved,
                audio: other,
            },
            MediaKind::Audio => MediaUnderstandingConfigView {
                audio: saved,
                image: other,
            },
        })
    }
}

/// 候选模型按模态过滤：必须启用、文本输出，且每个 Target 都接受该模态输入。
fn eligible_models(kind: MediaKind, models: &[MediaAdminModel]) -> Vec<EligibleMediaModel> {
    sorted_candidates(models, |route| {
        crate::platform::model_is_eligible(route, kind)
    })
}

/// `stt_bridge` 模式下的文本推理候选路由：已启用、用途为 `inference`、至少有一个有效 Target。
fn eligible_text_models(models: &[MediaAdminModel]) -> Vec<EligibleMediaModel> {
    sorted_candidates(models, crate::platform::model_is_text_inference_eligible)
}

fn sorted_candidates(
    models: &[MediaAdminModel],
    eligible_route: impl Fn(&crate::host::MediaRoute) -> bool,
) -> Vec<EligibleMediaModel> {
    let mut eligible = models
        .iter()
        .filter(|model| eligible_route(&model.route))
        .map(|model| model.view.clone())
        .collect::<Vec<_>>();
    eligible.sort_by(|left, right| {
        left.display_name
            .cmp(&right.display_name)
            .then(left.model_id.cmp(&right.model_id))
    });
    eligible
}

/// `stt_bridge` 模式下的语音转写候选路由：已启用、用途为 `audio_transcription`、至少有一个有效 Target。
fn eligible_stt_routes(models: &[MediaAdminModel]) -> Vec<EligibleSttRoute> {
    let mut eligible = models
        .iter()
        .filter(|model| crate::platform::model_is_stt_eligible(&model.route))
        .map(|model| EligibleSttRoute {
            id: model.view.id.clone(),
            model_id: model.view.model_id.clone(),
            display_name: model.view.display_name.clone(),
        })
        .collect::<Vec<_>>();
    eligible.sort_by(|left, right| {
        left.display_name
            .cmp(&right.display_name)
            .then(left.model_id.cmp(&right.model_id))
    });
    eligible
}

fn config_unavailable() -> MediaUnderstandingConfigError {
    MediaUnderstandingConfigError::new(
        "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE",
        "Media Understanding configuration is unavailable",
    )
}

pub struct MediaAdminModel {
    pub route: crate::host::MediaRoute,
    pub view: EligibleMediaModel,
}
pub enum MediaWriteError {
    Unavailable,
    Committed,
}
pub struct MediaSnapshot {
    pub config: AgentDefinitionConfig,
    pub revision: i64,
    pub audio: AudioUnderstandingConfig,
}
#[async_trait]
pub trait MediaAdminHost: Send + Sync {
    fn storage_available(&self) -> bool;
    async fn snapshot(&self, kind: MediaKind) -> Result<MediaSnapshot, ()>;
    async fn patch_config(
        &self,
        kind: MediaKind,
        revision: i64,
        config: &AgentDefinitionConfig,
        audio: Option<&AudioUnderstandingConfig>,
    ) -> Result<Option<i64>, MediaWriteError>;

    async fn models(&self) -> Result<Vec<MediaAdminModel>, ()>;
}
pub struct MediaAdmin {
    host: Arc<dyn MediaAdminHost>,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DisabledHost;

    #[async_trait]
    impl MediaAdminHost for DisabledHost {
        fn storage_available(&self) -> bool {
            false
        }

        async fn snapshot(&self, _kind: MediaKind) -> Result<MediaSnapshot, ()> {
            Ok(MediaSnapshot {
                config: Default::default(),
                revision: 0,
                audio: Default::default(),
            })
        }
        async fn patch_config(
            &self,
            _kind: MediaKind,
            _revision: i64,
            _config: &AgentDefinitionConfig,
            _audio: Option<&AudioUnderstandingConfig>,
        ) -> Result<Option<i64>, MediaWriteError> {
            panic!("unexpected config patch")
        }

        async fn models(&self) -> Result<Vec<MediaAdminModel>, ()> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn audio_receipt_cannot_adopt_a_later_writers_revision() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        #[derive(Default)]
        struct Race {
            written: AtomicBool,
            loads: AtomicUsize,
        }
        #[async_trait]
        impl MediaAdminHost for Race {
            fn storage_available(&self) -> bool {
                true
            }
            async fn models(&self) -> Result<Vec<MediaAdminModel>, ()> {
                let id = if self.loads.fetch_add(1, Ordering::SeqCst) == 0 {
                    "original"
                } else {
                    "replacement"
                };
                Ok(vec![admin_model(id, true, &["text", "audio"])])
            }
            async fn snapshot(&self, kind: MediaKind) -> Result<MediaSnapshot, ()> {
                let later = kind == MediaKind::Audio && self.written.load(Ordering::SeqCst);
                Ok(MediaSnapshot {
                    config: Default::default(),
                    revision: if later { 9 } else { 1 },
                    audio: AudioUnderstandingConfig {
                        default_language: later.then(|| "zh".into()),
                        ..Default::default()
                    },
                })
            }
            async fn patch_config(
                &self,
                _: MediaKind,
                _: i64,
                _: &AgentDefinitionConfig,
                _: Option<&AudioUnderstandingConfig>,
            ) -> Result<Option<i64>, MediaWriteError> {
                self.written.store(true, Ordering::SeqCst);
                Ok(Some(7))
            }
        }
        let host = Arc::new(Race::default());
        let admin = MediaAdmin::new(host.clone());
        admin
            .validate_media_understanding_update(MediaKind::Image, &Default::default(), None)
            .await
            .unwrap();
        assert_eq!(host.loads.load(Ordering::SeqCst), 0);
        let saved = admin
            .compare_and_update(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: Some("original".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    default_language: Some("en".into()),
                    ..Default::default()
                },
                1,
            )
            .await
            .unwrap();
        assert_eq!(host.loads.load(Ordering::SeqCst), 1);
        assert_eq!(saved.audio.state, MediaUnderstandingState::Available);
        assert_eq!(saved.audio.eligible_models[0].id, "original");
        assert_eq!(saved.audio.revision, Some(7));
        assert_eq!(saved.audio.default_language.as_deref(), Some("en"));
        assert_eq!(
            admin
                .get_media_understanding_config()
                .await
                .unwrap()
                .audio
                .revision,
            Some(9)
        );
    }
    struct UnavailableHost;

    #[async_trait]
    impl MediaAdminHost for UnavailableHost {
        fn storage_available(&self) -> bool {
            false
        }

        async fn snapshot(&self, _kind: MediaKind) -> Result<MediaSnapshot, ()> {
            panic!("unexpected config lookup")
        }
        async fn patch_config(
            &self,
            _kind: MediaKind,
            _revision: i64,
            _config: &AgentDefinitionConfig,
            _audio: Option<&AudioUnderstandingConfig>,
        ) -> Result<Option<i64>, MediaWriteError> {
            panic!("unexpected config patch")
        }

        async fn models(&self) -> Result<Vec<MediaAdminModel>, ()> {
            panic!("unexpected models lookup")
        }
    }

    #[tokio::test]
    async fn redacted_prompt_is_not_a_configuration_value() {
        let admin = MediaAdmin::new(Arc::new(DisabledHost));
        let err = admin
            .validate_media_understanding_update(
                MediaKind::Audio,
                &MediaUnderstandingConfigUpdate {
                    default_prompt: Some(" [redacted] ".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_input");
    }
    #[tokio::test]
    async fn media_config_defaults_to_disabled() {
        let config = MediaAdmin::new(Arc::new(DisabledHost))
            .get_media_understanding_config()
            .await
            .expect("Media Understanding config");

        assert_eq!(config.image.state, MediaUnderstandingState::Disabled);
        assert_eq!(config.audio.state, MediaUnderstandingState::Disabled);
    }

    #[tokio::test]
    async fn enabling_media_requires_runtime_storage() {
        let error = MediaAdmin::new(Arc::new(UnavailableHost))
            .update_media_understanding_config(
                MediaKind::Audio,
                MediaUnderstandingConfigUpdate {
                    enabled: true,
                    model_id: None,
                    thinking_level: None,
                    ..Default::default()
                },
            )
            .await
            .expect_err("Media runtime storage should be required");

        assert_eq!(error.code, "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE");
    }

    fn admin_model(id: &str, text_output: bool, input_modalities: &[&str]) -> MediaAdminModel {
        MediaAdminModel {
            route: crate::host::MediaRoute {
                id: id.into(),
                is_enabled: true,
                text_output,
                audio_transcription: false,
                targets: vec![crate::host::MediaTarget {
                    provider_id: "provider".into(),
                    model: id.into(),
                    input_modalities: input_modalities.iter().map(|m| (*m).into()).collect(),
                }],
            },
            view: EligibleMediaModel {
                id: id.into(),
                model_id: id.into(),
                display_name: id.into(),
                supported_thinking_levels: vec![ThinkingLevel::Medium],
            },
        }
    }

    #[test]
    fn candidates_require_the_kinds_input_and_text_output() {
        let models = vec![
            admin_model("vision-chat", true, &["text", "image"]),
            admin_model("image-generator", false, &["text", "image"]),
            admin_model("audio-chat", true, &["text", "audio"]),
            admin_model("omni", true, &["text", "image", "audio"]),
            admin_model("text-only", true, &["text"]),
        ];
        let ids = |kind| {
            eligible_models(kind, &models)
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(ids(MediaKind::Image), ["omni", "vision-chat"]);
        assert_eq!(ids(MediaKind::Audio), ["audio-chat", "omni"]);
    }
}
