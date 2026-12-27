//! Unified project-level advanced feature overrides and effective configuration resolution.
//!
//! Global advanced feature settings act as soft default templates. Each Project
//! stores sparse per-feature overrides in `projects.feature_overrides_json`
//! (`inherit` or `override`). Runtime consumers and admin endpoints resolve
//! effective configuration through [`EffectiveProjectConfigResolver`] so global
//! defaults = OFF never block an explicitly enabled Project override (provided
//! route/system prerequisites are valid), and global defaults = ON with a
//! Project override = OFF disables the capability only for that Project.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use stravia_media::MediaKind;
use stravia_media::admin::{
    AudioUnderstandingConfig, AudioUnderstandingMode, MediaUnderstandingKindView,
};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::agent::{AgentDefinitionConfig, AgentDefinitionId};
use stravia_runtime_contract::thinking::ThinkingLevel;
use stravia_web_search::{
    SettingsWebSearchConfigStore, WebSearchBackendDraft, WebSearchConfig, WebSearchConfigStore,
    WebSearchError,
};

use crate::Gateway;
use crate::db::models::DEFAULT_PROJECT_ID;
use crate::media_generation::{
    GenerationError, ImageGenerationConfig, MediaGenerationConfig, MediaGenerationValidation,
    SpeechGenerationConfig,
};

/// Override strategy indicator exposed alongside resolved values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureOverrideMode {
    #[default]
    Inherit,
    Override,
}

/// Generic per-feature override container using adjacent tagging to avoid
/// field-name collisions (e.g. `AudioUnderstandingOverride::mode`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "config", rename_all = "snake_case")]
pub enum FeatureOverride<T> {
    #[default]
    Inherit,
    Override(T),
}

impl<T> FeatureOverride<T> {
    pub fn mode(&self) -> FeatureOverrideMode {
        match self {
            Self::Inherit => FeatureOverrideMode::Inherit,
            Self::Override(_) => FeatureOverrideMode::Override,
        }
    }

    pub fn as_override(&self) -> Option<&T> {
        match self {
            Self::Inherit => None,
            Self::Override(value) => Some(value),
        }
    }
}

/// CLI 内置网页抓取的项目开关，不授予搜索或模型调用权限。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFetchConfig {
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchOverride {
    pub enabled: bool,
    #[serde(default)]
    pub backend: Option<WebSearchBackendDraft>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUnderstandingOverride {
    pub enabled: bool,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioUnderstandingOverride {
    pub enabled: bool,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub mode: AudioUnderstandingMode,
    #[serde(default)]
    pub stt_route_id: Option<String>,
    #[serde(default)]
    pub default_language: Option<String>,
    #[serde(default)]
    pub default_prompt: Option<String>,
    #[serde(default)]
    pub max_audio_duration_sec: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaUnderstandingOverrides {
    #[serde(default)]
    pub image: FeatureOverride<ImageUnderstandingOverride>,
    #[serde(default)]
    pub audio: FeatureOverride<AudioUnderstandingOverride>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaGenerationOverrides {
    #[serde(default)]
    pub image: FeatureOverride<ImageGenerationConfig>,
    #[serde(default)]
    pub speech: FeatureOverride<SpeechGenerationConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReversibleRedactionProjectOverride {
    pub enabled: bool,
    #[serde(default)]
    pub disabled_builtin_rules: Vec<String>,
    #[serde(default)]
    pub global_custom_rule_overrides: BTreeMap<String, bool>,
}

/// Strongly-typed schema persisted inside `projects.feature_overrides_json`.
///
/// Unknown top-level keys are preserved in `extra` so sibling feature domains
/// sharing the same JSON column are never clobbered on update.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectFeatureOverrides {
    #[serde(default)]
    pub web_search: FeatureOverride<WebSearchOverride>,
    /// 未覆写时沿用本项目有效的联网搜索开关。
    #[serde(default)]
    pub web_fetch: FeatureOverride<WebFetchConfig>,
    #[serde(default)]
    pub media_understanding: MediaUnderstandingOverrides,
    #[serde(default)]
    pub media_generation: MediaGenerationOverrides,
    #[serde(default)]
    pub reversible_redaction: FeatureOverride<ReversibleRedactionProjectOverride>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ProjectFeatureOverrides {
    pub(crate) fn web_fetch_enabled(&self, search_enabled: bool) -> bool {
        self.web_fetch
            .as_override()
            .map_or(search_enabled, |config| config.enabled)
    }

    pub fn from_json(value: &serde_json::Value) -> anyhow::Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(value.clone())
            .context("invalid projects.feature_overrides_json payload")
    }

    pub fn to_json(&self) -> anyhow::Result<serde_json::Value> {
        let value = serde_json::to_value(self)?;
        if !value.is_object() {
            anyhow::bail!("serialized ProjectFeatureOverrides must be a JSON object");
        }
        Ok(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EffectiveReversibleRedactionConfig {
    pub enabled: bool,
    pub disabled_builtin_rules: Vec<String>,
    pub global_custom_rule_overrides: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveReversibleRedactionView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<ReversibleRedactionProjectOverride>,
    pub effective: EffectiveReversibleRedactionConfig,
    pub global_enabled: bool,
}

/// Resolved effective advanced feature configuration for a Project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveProjectConfig {
    pub project_id: String,
    pub overrides: ProjectFeatureOverrides,
    pub web_search: WebSearchConfig,
    pub global_web_search_enabled: bool,
    pub media_understanding_image: AgentDefinitionConfig,
    pub global_media_understanding_image_enabled: bool,
    pub media_understanding_audio: AgentDefinitionConfig,
    pub global_media_understanding_audio_enabled: bool,
    pub media_understanding_audio_settings: AudioUnderstandingConfig,
    pub media_generation: MediaGenerationConfig,
    pub global_media_generation_image_enabled: bool,
    pub global_media_generation_speech_enabled: bool,
    pub reversible_redaction: EffectiveReversibleRedactionConfig,
    pub global_reversible_redaction_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveWebSearchView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<WebSearchOverride>,
    pub effective: WebSearchConfig,
    pub global_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaUnderstandingImageView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<ImageUnderstandingOverride>,
    pub effective: MediaUnderstandingKindView,
    pub global_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaUnderstandingAudioView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<AudioUnderstandingOverride>,
    pub effective: MediaUnderstandingKindView,
    pub global_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaUnderstandingView {
    pub image: EffectiveMediaUnderstandingImageView,
    pub audio: EffectiveMediaUnderstandingAudioView,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaGenerationImageView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<ImageGenerationConfig>,
    pub effective: ImageGenerationConfig,
    pub validation: MediaGenerationValidation,
    pub global_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaGenerationSpeechView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<SpeechGenerationConfig>,
    pub effective: SpeechGenerationConfig,
    pub validation: MediaGenerationValidation,
    pub global_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct EffectiveMediaGenerationView {
    pub image: EffectiveMediaGenerationImageView,
    pub speech: EffectiveMediaGenerationSpeechView,
}

/// 项目网页读取覆写与继承后的实际开关。
#[derive(Clone, Debug, Serialize)]
pub struct EffectiveWebFetchView {
    pub mode: FeatureOverrideMode,
    #[serde(rename = "override")]
    pub feature_override: FeatureOverride<WebFetchConfig>,
    pub effective: WebFetchConfig,
}

/// Admin API view returned by `GET /api/v1/projects/{id}/effective-config`
/// and by per-feature override `PUT` handlers.
#[derive(Clone, Debug, Serialize)]
pub struct EffectiveProjectConfigView {
    pub project_id: String,
    pub web_search: EffectiveWebSearchView,
    pub web_fetch: EffectiveWebFetchView,
    pub media_understanding: EffectiveMediaUnderstandingView,
    pub media_generation: EffectiveMediaGenerationView,
    pub reversible_redaction: EffectiveReversibleRedactionView,
}

/// Unified resolver merging global default templates with per-project overrides.
#[derive(Clone)]
pub struct EffectiveProjectConfigResolver {
    gateway: Gateway,
}

impl EffectiveProjectConfigResolver {
    pub fn new(gateway: Gateway) -> Self {
        Self { gateway }
    }

    pub(crate) async fn resolve_tool_project_id(
        &self,
        project_id: &str,
        principal: &Principal,
    ) -> String {
        let trimmed = project_id.trim();
        if !trimmed.is_empty() && trimmed != DEFAULT_PROJECT_ID {
            return trimmed.to_owned();
        }
        self.resolve_project_id_for_principal(principal).await
    }

    /// CLI 使用授权项目；Key 从当前绑定解析，
    /// Key 在没有认证存储时回退到 [`DEFAULT_PROJECT_ID`]。
    pub async fn resolve_project_id_for_principal(&self, principal: &Principal) -> String {
        if let Some((_, project_id)) = principal.cli_identity() {
            return project_id.to_owned();
        }
        let Some(auth) = self.gateway.storage.auth() else {
            return DEFAULT_PROJECT_ID.to_owned();
        };
        match auth
            .find_api_key_by_id(principal.api_key_id().expect("non-CLI principal"))
            .await
        {
            Ok(Some(record)) if !record.project_id.trim().is_empty() => record.project_id,
            Ok(_) => DEFAULT_PROJECT_ID.to_owned(),
            Err(error) => {
                tracing::warn!(
                    api_key_id = principal.api_key_id(),
                    %error,
                    "failed to resolve project_id for principal; falling back to default project"
                );
                DEFAULT_PROJECT_ID.to_owned()
            }
        }
    }

    pub async fn load_overrides(
        &self,
        project_id: &str,
    ) -> anyhow::Result<ProjectFeatureOverrides> {
        if let Some(auth) = self.gateway.storage.auth()
            && let Some(project) = auth.find_project_by_id(project_id).await?
        {
            return ProjectFeatureOverrides::from_json(&project.feature_overrides_json);
        }
        if let Some(store) = self.gateway.storage.projects()
            && let Some(project) = store.get(project_id).await?
        {
            return ProjectFeatureOverrides::from_json(&project.feature_overrides);
        }
        Ok(ProjectFeatureOverrides::default())
    }

    pub async fn resolve_web_search(
        &self,
        project_id: &str,
    ) -> Result<WebSearchConfig, WebSearchError> {
        let global = SettingsWebSearchConfigStore::new(Arc::new(
            crate::web_search::host::SearchSettings(self.gateway.storage.clone()),
        ))
        .load()
        .await?;
        let overrides = self.load_overrides(project_id).await.map_err(|error| {
            tracing::warn!(
                project_id,
                %error,
                "failed to load project feature overrides for web search"
            );
            WebSearchError::new("config_unavailable", "Project configuration is unavailable")
        })?;
        Ok(merge_web_search(global, &overrides.web_search))
    }

    /// 同一份项目覆写同时决定网页和搜索。显式网页开关不依赖搜索后端或全局配置。
    pub(crate) async fn cli_web_access(
        &self,
        project: &crate::storage::traits::ProjectAccessRecord,
        include_search: bool,
    ) -> anyhow::Result<(bool, Option<WebSearchConfig>)> {
        let overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides_json)?;
        let fetch = overrides.web_fetch.as_override();
        if !include_search && let Some(fetch) = fetch {
            return Ok((fetch.enabled, None));
        }
        let global = SettingsWebSearchConfigStore::new(Arc::new(
            crate::web_search::host::SearchSettings(self.gateway.storage.clone()),
        ));
        let search = match global.load().await {
            Ok(config) => merge_web_search(config, &overrides.web_search),
            Err(error) => {
                tracing::warn!(project_id = %project.id, code = %error.code, "Web Search configuration unavailable");
                return Ok((fetch.is_some_and(|f| f.enabled), None));
            }
        };
        Ok((
            overrides.web_fetch_enabled(search.enabled),
            (include_search && search.enabled).then_some(search),
        ))
    }

    pub async fn resolve_web_search_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<WebSearchConfig, WebSearchError> {
        let project_id = self.resolve_project_id_for_principal(principal).await;
        self.resolve_web_search(&project_id).await
    }

    /// CLI 追问按本次项目授权记录解析一次原模态。仅继承时需要读取全局音频配置。
    pub(crate) async fn cli_media_config(
        &self,
        project: &crate::storage::traits::ProjectAccessRecord,
        kind: MediaKind,
    ) -> anyhow::Result<(AgentDefinitionConfig, AudioUnderstandingConfig)> {
        let overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides_json)?
            .media_understanding;
        let snapshot = self
            .gateway
            .media_snapshot(kind, matches!(overrides.audio, FeatureOverride::Inherit))
            .await?;
        let definition = snapshot.config;
        Ok(match kind {
            MediaKind::Image => (
                merge_image_understanding(definition, &overrides.image),
                Default::default(),
            ),
            MediaKind::Audio => {
                let audio =
                    if matches!(overrides.audio, FeatureOverride::Inherit) && definition.enabled {
                        snapshot.audio
                    } else {
                        Default::default()
                    };
                merge_audio_understanding(definition, audio, &overrides.audio)
            }
        })
    }

    pub async fn resolve_media_understanding_image(
        &self,
        project_id: &str,
    ) -> anyhow::Result<AgentDefinitionConfig> {
        let global = self
            .gateway
            .media_snapshot(MediaKind::Image, false)
            .await?
            .config;
        let overrides = self.load_overrides(project_id).await?;
        Ok(merge_image_understanding(
            global,
            &overrides.media_understanding.image,
        ))
    }

    pub async fn resolve_media_understanding_audio(
        &self,
        project_id: &str,
    ) -> anyhow::Result<(AgentDefinitionConfig, AudioUnderstandingConfig)> {
        let overrides = self.load_overrides(project_id).await?;
        let snapshot = self
            .gateway
            .media_snapshot(
                MediaKind::Audio,
                matches!(
                    overrides.media_understanding.audio,
                    FeatureOverride::Inherit
                ),
            )
            .await?;
        let (global_def, global_audio) = (snapshot.config, snapshot.audio);
        Ok(merge_audio_understanding(
            global_def,
            global_audio,
            &overrides.media_understanding.audio,
        ))
    }

    pub async fn resolve_media_understanding_for_principal(
        &self,
        principal: &Principal,
        definition_id: &AgentDefinitionId,
    ) -> anyhow::Result<Option<AgentDefinitionConfig>> {
        let Some(kind) = MediaKind::from_definition_id(definition_id.as_str()) else {
            return Ok(None);
        };
        let project_id = self.resolve_project_id_for_principal(principal).await;
        let config = match kind {
            MediaKind::Image => self.resolve_media_understanding_image(&project_id).await?,
            MediaKind::Audio => self.resolve_media_understanding_audio(&project_id).await?.0,
        };
        Ok(Some(config))
    }

    pub async fn resolve_audio_config_for_principal(
        &self,
        principal: &Principal,
    ) -> anyhow::Result<AudioUnderstandingConfig> {
        let project_id = self.resolve_project_id_for_principal(principal).await;
        Ok(self.resolve_media_understanding_audio(&project_id).await?.1)
    }

    pub async fn resolve_media_generation(
        &self,
        project_id: &str,
    ) -> Result<MediaGenerationConfig, GenerationError> {
        let global = crate::media_generation::config::load(&self.gateway).await?;
        let overrides = self.load_overrides(project_id).await.map_err(|error| {
            tracing::warn!(
                project_id,
                %error,
                "failed to load project feature overrides for media generation"
            );
            GenerationError::new(
                "media_generation_unavailable",
                "Project media generation configuration is unavailable",
            )
        })?;
        Ok(merge_media_generation(global, &overrides.media_generation))
    }

    pub async fn resolve_media_generation_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<MediaGenerationConfig, GenerationError> {
        let project_id = self.resolve_project_id_for_principal(principal).await;
        self.resolve_media_generation(&project_id).await
    }

    pub async fn resolve_reversible_redaction(
        &self,
        project_id: &str,
    ) -> Result<
        EffectiveReversibleRedactionConfig,
        stravia_runtime_contract::redaction::RedactionError,
    > {
        let global = crate::reversible_redaction::read_policy(
            &self.gateway.storage,
            &self.gateway.retention,
        )
        .await?;
        let overrides = self.load_overrides(project_id).await.map_err(|error| {
            tracing::warn!(
                project_id,
                %error,
                "failed to load project feature overrides for reversible redaction"
            );
            stravia_runtime_contract::redaction::RedactionError::Storage
        })?;
        Ok(merge_reversible_redaction(
            global.enabled,
            &global.disabled_rules,
            &overrides.reversible_redaction,
        ))
    }

    pub async fn resolve_reversible_redaction_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<
        EffectiveReversibleRedactionConfig,
        stravia_runtime_contract::redaction::RedactionError,
    > {
        let project_id = self.resolve_project_id_for_principal(principal).await;
        self.resolve_reversible_redaction(&project_id).await
    }

    pub async fn resolve_all(&self, project_id: &str) -> anyhow::Result<EffectiveProjectConfig> {
        let project = self
            .gateway
            .storage
            .projects()
            .context("project store is unavailable")?
            .get(project_id)
            .await?
            .context("project not found")?;
        let overrides = ProjectFeatureOverrides::from_json(&project.feature_overrides)?;

        let global_web_search = SettingsWebSearchConfigStore::new(Arc::new(
            crate::web_search::host::SearchSettings(self.gateway.storage.clone()),
        ))
        .load()
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
        let global_web_search_enabled = global_web_search.enabled;
        let web_search = merge_web_search(global_web_search, &overrides.web_search);

        let global_image = self
            .gateway
            .media_snapshot(MediaKind::Image, false)
            .await?
            .config;
        let global_media_understanding_image_enabled = global_image.enabled;
        let media_understanding_image =
            merge_image_understanding(global_image, &overrides.media_understanding.image);

        let snapshot = self
            .gateway
            .media_snapshot(
                MediaKind::Audio,
                matches!(
                    overrides.media_understanding.audio,
                    FeatureOverride::Inherit
                ),
            )
            .await?;
        let (global_audio_def, global_audio_settings) = (snapshot.config, snapshot.audio);
        let global_media_understanding_audio_enabled = global_audio_def.enabled;
        let (media_understanding_audio, media_understanding_audio_settings) =
            merge_audio_understanding(
                global_audio_def,
                global_audio_settings,
                &overrides.media_understanding.audio,
            );

        let global_media_gen = crate::media_generation::config::load(&self.gateway)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let global_media_generation_image_enabled = global_media_gen.image.enabled;
        let global_media_generation_speech_enabled = global_media_gen.speech.enabled;
        let media_generation =
            merge_media_generation(global_media_gen, &overrides.media_generation);

        let global_redaction = crate::reversible_redaction::read_policy(
            &self.gateway.storage,
            &self.gateway.retention,
        )
        .await?;
        let global_reversible_redaction_enabled = global_redaction.enabled;
        let reversible_redaction = merge_reversible_redaction(
            global_redaction.enabled,
            &global_redaction.disabled_rules,
            &overrides.reversible_redaction,
        );

        Ok(EffectiveProjectConfig {
            project_id: project.id,
            overrides,
            web_search,
            global_web_search_enabled,
            media_understanding_image,
            global_media_understanding_image_enabled,
            media_understanding_audio,
            global_media_understanding_audio_enabled,
            media_understanding_audio_settings,
            media_generation,
            global_media_generation_image_enabled,
            global_media_generation_speech_enabled,
            reversible_redaction,
            global_reversible_redaction_enabled,
        })
    }

    pub async fn resolve_view(
        &self,
        project_id: &str,
    ) -> anyhow::Result<EffectiveProjectConfigView> {
        let resolved = self.resolve_all(project_id).await?;
        let media_admin = self.gateway.media_admin();

        let image_effective_view = media_admin
            .kind_view_for(
                MediaKind::Image,
                resolved.media_understanding_image.clone(),
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let audio_effective_view = media_admin
            .kind_view_for(
                MediaKind::Audio,
                resolved.media_understanding_audio.clone(),
                Some(resolved.media_understanding_audio_settings.clone()),
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let image_gen_validation = crate::media_generation::config::validation_for_image(
            &self.gateway,
            &resolved.media_generation.image,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
        let speech_gen_validation = crate::media_generation::config::validation_for_speech(
            &self.gateway,
            &resolved.media_generation.speech,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;

        Ok(EffectiveProjectConfigView {
            project_id: resolved.project_id,
            web_fetch: EffectiveWebFetchView {
                mode: resolved.overrides.web_fetch.mode(),
                effective: WebFetchConfig {
                    enabled: resolved
                        .overrides
                        .web_fetch_enabled(resolved.web_search.enabled),
                },
                feature_override: resolved.overrides.web_fetch,
            },
            web_search: EffectiveWebSearchView {
                mode: resolved.overrides.web_search.mode(),
                feature_override: resolved.overrides.web_search,
                effective: resolved.web_search,
                global_enabled: resolved.global_web_search_enabled,
            },
            media_understanding: EffectiveMediaUnderstandingView {
                image: EffectiveMediaUnderstandingImageView {
                    mode: resolved.overrides.media_understanding.image.mode(),
                    feature_override: resolved.overrides.media_understanding.image,
                    effective: image_effective_view,
                    global_enabled: resolved.global_media_understanding_image_enabled,
                },
                audio: EffectiveMediaUnderstandingAudioView {
                    mode: resolved.overrides.media_understanding.audio.mode(),
                    feature_override: resolved.overrides.media_understanding.audio,
                    effective: audio_effective_view,
                    global_enabled: resolved.global_media_understanding_audio_enabled,
                },
            },
            media_generation: EffectiveMediaGenerationView {
                image: EffectiveMediaGenerationImageView {
                    mode: resolved.overrides.media_generation.image.mode(),
                    feature_override: resolved.overrides.media_generation.image,
                    effective: resolved.media_generation.image,
                    validation: image_gen_validation,
                    global_enabled: resolved.global_media_generation_image_enabled,
                },
                speech: EffectiveMediaGenerationSpeechView {
                    mode: resolved.overrides.media_generation.speech.mode(),
                    feature_override: resolved.overrides.media_generation.speech,
                    effective: resolved.media_generation.speech,
                    validation: speech_gen_validation,
                    global_enabled: resolved.global_media_generation_speech_enabled,
                },
            },
            reversible_redaction: EffectiveReversibleRedactionView {
                mode: resolved.overrides.reversible_redaction.mode(),
                feature_override: resolved.overrides.reversible_redaction,
                effective: resolved.reversible_redaction,
                global_enabled: resolved.global_reversible_redaction_enabled,
            },
        })
    }
}

fn merge_web_search(
    global: WebSearchConfig,
    override_cfg: &FeatureOverride<WebSearchOverride>,
) -> WebSearchConfig {
    match override_cfg {
        FeatureOverride::Inherit => global,
        FeatureOverride::Override(ws) => WebSearchConfig {
            revision: global.revision,
            enabled: ws.enabled,
            backend: ws.backend.clone(),
            updated_at: global.updated_at,
        },
    }
}

fn merge_image_understanding(
    global: AgentDefinitionConfig,
    override_cfg: &FeatureOverride<ImageUnderstandingOverride>,
) -> AgentDefinitionConfig {
    match override_cfg {
        FeatureOverride::Inherit => global,
        FeatureOverride::Override(img) => AgentDefinitionConfig {
            enabled: img.enabled,
            model_id: img.model_id.clone(),
            thinking_level: img.thinking_level,
        },
    }
}

fn merge_audio_understanding(
    global_def: AgentDefinitionConfig,
    global_audio: AudioUnderstandingConfig,
    override_cfg: &FeatureOverride<AudioUnderstandingOverride>,
) -> (AgentDefinitionConfig, AudioUnderstandingConfig) {
    match override_cfg {
        FeatureOverride::Inherit => (global_def, global_audio),
        FeatureOverride::Override(audio) => (
            AgentDefinitionConfig {
                enabled: audio.enabled,
                model_id: audio.model_id.clone(),
                thinking_level: audio.thinking_level,
            },
            AudioUnderstandingConfig {
                mode: audio.mode,
                stt_route_id: audio.stt_route_id.clone(),
                default_language: audio.default_language.clone(),
                default_prompt: audio.default_prompt.clone(),
                max_audio_duration_sec: audio.max_audio_duration_sec,
            },
        ),
    }
}

fn merge_media_generation(
    global: MediaGenerationConfig,
    overrides: &MediaGenerationOverrides,
) -> MediaGenerationConfig {
    MediaGenerationConfig {
        image: match &overrides.image {
            FeatureOverride::Inherit => global.image,
            FeatureOverride::Override(image) => image.clone(),
        },
        speech: match &overrides.speech {
            FeatureOverride::Inherit => global.speech,
            FeatureOverride::Override(speech) => speech.clone(),
        },
    }
}

pub(crate) fn merge_reversible_redaction(
    global_enabled: bool,
    global_disabled_builtin_rules: &std::collections::BTreeSet<String>,
    override_cfg: &FeatureOverride<ReversibleRedactionProjectOverride>,
) -> EffectiveReversibleRedactionConfig {
    match override_cfg {
        FeatureOverride::Inherit => EffectiveReversibleRedactionConfig {
            enabled: global_enabled,
            disabled_builtin_rules: global_disabled_builtin_rules.iter().cloned().collect(),
            global_custom_rule_overrides: BTreeMap::new(),
        },
        FeatureOverride::Override(cfg) => {
            let disabled_set: std::collections::BTreeSet<String> =
                cfg.disabled_builtin_rules.iter().cloned().collect();
            EffectiveReversibleRedactionConfig {
                enabled: cfg.enabled,
                disabled_builtin_rules: disabled_set.into_iter().collect(),
                global_custom_rule_overrides: cfg.global_custom_rule_overrides.clone(),
            }
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn tool_project_resolution_prefers_explicit_non_default_project() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let resolver = gateway.effective_project_config();
    let principal = Principal::cli("owner".into(), "bound".into());
    for (context, expected) in [
        ("  ", "bound"),
        (format!(" {DEFAULT_PROJECT_ID} ").as_str(), "bound"),
        (" explicit ", "explicit"),
    ] {
        assert_eq!(
            resolver.resolve_tool_project_id(context, &principal).await,
            expected
        );
    }
}

/// Bridges [`EffectiveProjectConfigResolver`] into `AgentRunner` so built-in
/// media understanding agents resolve effective per-project model, thinking
/// level, and enabled state.
pub(crate) struct GatewayAgentDefinitionConfigResolver(pub(crate) Gateway);

#[async_trait::async_trait]
impl crate::agent::AgentDefinitionConfigResolver for GatewayAgentDefinitionConfigResolver {
    async fn model_limits(
        &self,
        model_id: &str,
        capability_grant: bool,
    ) -> Result<(Option<u32>, Option<u64>), stravia_runtime_contract::agent::AgentRunError> {
        // 与 Model Turn 一致：能力授权使用内部路由 ID，普通绑定使用公开模型名。
        let route = {
            let cache = self.0.model_cache.load();
            if capability_grant {
                cache.get_by_id(model_id)
            } else {
                cache.resolve(model_id)
            }
            .cloned()
        };
        let Some(mut route) = route else {
            return Ok((None, None));
        };
        crate::admin_seam::project_basic_route_targets(&self.0, std::slice::from_mut(&mut route))
            .await
            .map_err(|error| {
                stravia_runtime_contract::agent::AgentRunError::new(
                    "model_unavailable",
                    error.to_string(),
                )
            })?;
        Ok((route.max_output_tokens, route.context_window))
    }

    async fn resolve(
        &self,
        principal: &Principal,
        definition_id: &AgentDefinitionId,
    ) -> Result<Option<AgentDefinitionConfig>, stravia_runtime_contract::agent::AgentRunError> {
        self.0
            .effective_project_config()
            .resolve_media_understanding_for_principal(principal, definition_id)
            .await
            .map_err(|error| {
                stravia_runtime_contract::agent::AgentRunError::new(
                    "definition_unavailable",
                    error.to_string(),
                )
            })
    }
}
