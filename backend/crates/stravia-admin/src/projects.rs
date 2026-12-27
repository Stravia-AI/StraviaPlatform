use super::*;

/// 资源已持久化，后续刷新或生命周期通知失败；调用方不得重放写入。
#[derive(Debug)]
pub struct ProjectCommitted;

impl std::fmt::Display for ProjectCommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Project saved, but follow-up processing failed. Reload the project before making changes.")
    }
}

/// Allowlisted client capabilities and user billing only. Never serialize a RouteConfig here.
#[derive(Serialize)]
pub struct ProjectModel {
    pub(super) id: stravia_core::db::identity::RouteKey,
    pub(super) model_id: stravia_core::db::identity::RouteId,
    pub(super) display_name: Option<String>,
    pub(super) purpose: RoutePurpose,
    pub(super) is_enabled: bool,
    pub(super) billing: Option<stravia_core::pricing::BillingConfig>,
    pub(super) modalities: Option<stravia_core::provider_models::ModelModalities>,
    pub(super) context_window: Option<u64>,
    pub(super) max_output_tokens: Option<u32>,
    pub(super) supports_image_input: bool,
    pub(super) supports_remote_compaction: bool,
    pub(super) default_thinking_level: Option<String>,
    pub(super) supported_thinking_levels: Vec<stravia_runtime_contract::thinking::ThinkingLevel>,
}

impl AdminService {
    // ── Projects ──

    pub async fn list_projects(&self) -> anyhow::Result<Vec<ProjectWithBindings>> {
        self.projects_store()?.list().await
    }

    pub async fn get_project(&self, id: &str) -> anyhow::Result<ProjectWithBindings> {
        self.projects_store()?
            .get(id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("project not found"))
    }

    /// Creates a project with its built-in icon and refreshes admission limits.
    /// Returns an error on invalid configuration, duplicate names or storage failure.
    pub async fn create_project(
        &self,
        input: CreateProject,
    ) -> anyhow::Result<ProjectWithBindings> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let name = normalize_name(&input.name, "project name")?;
        self.ensure_project_name_unique(None, &name).await?;
        let rpm_limit = validate_project_rpm_limit(input.rpm_limit)?;
        let (allow_all_models, model_ids) = stravia_core::storage::resolve_create_model_scope(
            input.allow_all_models,
            &input.model_ids,
        )?;
        let result = self
            .projects_store()?
            .create(CreateProject {
                name,
                icon: input.icon,
                description: input.description.trim().to_owned(),
                is_enabled: Some(input.is_enabled.unwrap_or(true)),
                rpm_limit,
                spend_limit: input.spend_limit,
                spend_reset_policy: input.spend_reset_policy,
                allow_all_models: Some(allow_all_models),
                model_ids,
            })
            .await?;
        self.gw.project_admission.set_limit(&result.id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(ProjectCommitted)?;
        Ok(result)
    }

    /// Updates project settings, preserving an omitted icon in the storage transaction.
    /// Fails for unknown projects, invalid settings, duplicate names or storage errors.
    pub async fn update_project(
        &self,
        id: &str,
        input: UpdateProject,
    ) -> anyhow::Result<ProjectWithBindings> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let current = self
            .projects_store()?
            .get(id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("project not found"))?;

        let name = normalize_name(&input.name.unwrap_or(current.name), "project name")?;
        self.ensure_project_name_unique(Some(id), &name).await?;
        let description = input
            .description
            .map(|value| value.trim().to_owned())
            .unwrap_or(current.description);
        let is_enabled = input.is_enabled.unwrap_or(current.is_enabled);
        let rpm_limit = match input.rpm_limit {
            Some(value) => validate_project_rpm_limit(value)?,
            None => current.rpm_limit,
        };
        let (allow_all_models, model_ids) = stravia_core::storage::resolve_update_model_scope(
            current.allow_all_models,
            input.allow_all_models,
            input.model_ids.as_deref(),
        )?;

        let result = self
            .projects_store()?
            .update(
                id,
                UpdateProject {
                    name: Some(name),
                    icon: input.icon,
                    description: Some(description),
                    is_enabled: Some(is_enabled),
                    rpm_limit: Some(rpm_limit),
                    spend_limit: input.spend_limit,
                    spend_reset_policy: input.spend_reset_policy,
                    allow_all_models: Some(allow_all_models),
                    model_ids,
                },
            )
            .await?;
        self.gw.project_admission.set_limit(id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(ProjectCommitted)?;
        Ok(result)
    }

    pub async fn delete_project(&self, id: &str) -> anyhow::Result<()> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let project = self
            .projects_store()?
            .get(id)
            .await?
            .with_context(|| crate::AdminErrorKind::NotFound.plain("project not found"))?;

        if project.is_default {
            return Err(AdminErrorKind::Conflict.error(
                "PROJECT_DEFAULT_PROTECTED_CONFLICT",
                "the default project cannot be deleted",
                serde_json::json!({ "project_id": id }),
            ));
        }

        let assigned_keys = self
            .projects_store()?
            .list_api_key_ids_and_names(id)
            .await?;
        if !assigned_keys.is_empty() {
            let blockers = assigned_keys
                .into_iter()
                .map(|(key_id, key_name)| stravia_core::ResourceBlocker {
                    kind: "api_key".to_owned(),
                    id: key_id,
                    label: key_name,
                    detail: None,
                })
                .collect();
            return Err(anyhow::Error::new(stravia_core::ResourceInUseError::new(
                "project still has assigned API keys",
                blockers,
            )));
        }

        let hook = self.gw.project_lifecycle_hook();
        let hook_blockers = hook.before_delete_project(id).await?;
        if !hook_blockers.is_empty() {
            return Err(anyhow::Error::new(stravia_core::ResourceInUseError::new(
                "project is still referenced",
                hook_blockers,
            )));
        }

        self.projects_store()?.delete(id).await?;
        self.gw.project_admission.remove_project(id);
        hook.on_project_deleted(id)
            .await
            .context(ProjectCommitted)?;
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(ProjectCommitted)?;
        Ok(())
    }

    async fn ensure_project_name_unique(
        &self,
        exclude_id: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        if self
            .projects_store()?
            .exists_by_name(name, exclude_id)
            .await?
        {
            return Err(AdminErrorKind::Conflict.error(
                "PROJECT_NAME_CONFLICT",
                &format!("project name already exists: {name}"),
                serde_json::json!({ "name": name }),
            ));
        }
        Ok(())
    }

    pub async fn get_project_effective_config(
        &self,
        project_id: &str,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        self.gw
            .effective_project_config()
            .resolve_view(project_id)
            .await
    }

    async fn finish_override(
        &self,
        project_id: &str,
    ) -> anyhow::Result<stravia_core::EffectiveProjectConfigView> {
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(ProjectCommitted)?;
        self.get_project_effective_config(project_id)
            .await
            .context(ProjectCommitted)
    }

    /// 单独保存 CLI 内置网页读取权限，继承时跟随项目联网搜索。项目或存储不可用时返回错误。
    pub async fn update_project_web_fetch_override(
        &self,
        project_id: &str,
        input: stravia_core::FeatureOverride<stravia_core::project_features::WebFetchConfig>,
    ) -> anyhow::Result<stravia_core::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides =
            stravia_core::ProjectFeatureOverrides::from_json(&project.feature_overrides)?;
        overrides.web_fetch = input;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_web_search_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::project_features::WebSearchOverride,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let _media_lock = self.gw.route_media_mutation.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;
        let previous_backend = overrides
            .web_search
            .as_override()
            .and_then(|ws| ws.backend.clone());

        if let stravia_core::project_features::FeatureOverride::Override(ws) = &input {
            let candidate = stravia_web_search::WebSearchConfig {
                revision: 0,
                enabled: ws.enabled,
                backend: ws.backend.clone(),
                updated_at: String::new(),
            };
            self.search_admin()
                .validate_web_search_override(&candidate, previous_backend.as_ref())
                .await
                .map_err(|error| {
                    override_error(
                        error.code,
                        &error.message,
                        serde_json::json!({ "project_id": project_id, "feature": "web_search" }),
                    )
                })?;
        }

        overrides.web_search = input;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_media_understanding_image_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::project_features::ImageUnderstandingOverride,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let _media_lock = self.gw.route_media_mutation.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;

        if let stravia_core::project_features::FeatureOverride::Override(img) = &input {
            let update = stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: img.enabled,
                model_id: img.model_id.clone(),
                thinking_level: img.thinking_level,
                ..Default::default()
            };
            self.media_admin()
                .validate_media_understanding_update(stravia_media::MediaKind::Image, &update, None)
                .await
                .map_err(|error| {
                    override_error(error.code,
                        &error.message,
                        serde_json::json!({ "project_id": project_id, "feature": "media_understanding.image" }),
                    )
                })?;
        }

        overrides.media_understanding.image = input;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_media_understanding_audio_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::project_features::AudioUnderstandingOverride,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let _media_lock = self.gw.route_media_mutation.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;

        let normalized = match input {
            stravia_core::project_features::FeatureOverride::Inherit => {
                stravia_core::project_features::FeatureOverride::Inherit
            }
            stravia_core::project_features::FeatureOverride::Override(audio) => {
                let update = stravia_media::admin::MediaUnderstandingConfigUpdate {
                    enabled: audio.enabled,
                    model_id: audio.model_id.clone(),
                    thinking_level: audio.thinking_level,
                    mode: Some(audio.mode),
                    stt_route_id: audio.stt_route_id.clone(),
                    default_language: audio.default_language.clone(),
                    default_prompt: audio.default_prompt.clone(),
                    max_audio_duration_sec: audio.max_audio_duration_sec,
                };
                let normalized_audio = self
                    .media_admin()
                    .validate_media_understanding_update(
                        stravia_media::MediaKind::Audio,
                        &update,
                        Some(audio.mode),
                    )
                    .await
                    .map_err(|error| {
                        override_error(error.code,
                            &error.message,
                            serde_json::json!({ "project_id": project_id, "feature": "media_understanding.audio" }),
                        )
                    })?
                    .unwrap_or_default();
                stravia_core::project_features::FeatureOverride::Override(
                    stravia_core::project_features::AudioUnderstandingOverride {
                        enabled: audio.enabled,
                        model_id: audio.model_id,
                        thinking_level: audio.thinking_level,
                        mode: normalized_audio.mode,
                        stt_route_id: normalized_audio.stt_route_id,
                        default_language: normalized_audio.default_language,
                        default_prompt: normalized_audio.default_prompt,
                        max_audio_duration_sec: normalized_audio.max_audio_duration_sec,
                    },
                )
            }
        };

        overrides.media_understanding.audio = normalized;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_media_generation_image_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::media_generation::ImageGenerationConfig,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;
        overrides.media_generation.image = input;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_media_generation_speech_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::media_generation::SpeechGenerationConfig,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;
        overrides.media_generation.speech = input;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn update_project_reversible_redaction_override(
        &self,
        project_id: &str,
        input: stravia_core::project_features::FeatureOverride<
            stravia_core::project_features::ReversibleRedactionProjectOverride,
        >,
    ) -> anyhow::Result<stravia_core::project_features::EffectiveProjectConfigView> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let project = self.get_project(project_id).await?;
        let mut overrides = stravia_core::project_features::ProjectFeatureOverrides::from_json(
            &project.feature_overrides,
        )?;

        let normalized = match input {
            stravia_core::project_features::FeatureOverride::Inherit => {
                stravia_core::project_features::FeatureOverride::Inherit
            }
            stravia_core::project_features::FeatureOverride::Override(cfg) => {
                let catalog = stravia_credential_protection::rule_catalog().await?;
                let known_builtin: std::collections::BTreeSet<&str> =
                    catalog.rules.iter().map(|rule| rule.id.as_str()).collect();
                if let Some(unknown) = cfg
                    .disabled_builtin_rules
                    .iter()
                    .find(|id| !known_builtin.contains(id.as_str()))
                {
                    return Err(AdminErrorKind::Invalid.error(
                        "credential_rule_unknown",
                        &format!("Credential rule `{unknown}` is not a built-in rule"),
                        serde_json::json!({ "rule_id": unknown }),
                    ));
                }
                if !cfg.global_custom_rule_overrides.is_empty() {
                    let global_rules = self.gw.redaction.custom_rules.list().await?;
                    let known_global: std::collections::BTreeSet<&str> =
                        global_rules.iter().map(|rule| rule.id.as_str()).collect();
                    if let Some(unknown) = cfg
                        .global_custom_rule_overrides
                        .keys()
                        .find(|id| !known_global.contains(id.as_str()))
                    {
                        return Err(AdminErrorKind::Invalid.error(
                            "custom_credential_rule_not_found",
                            &format!("Global custom credential rule `{unknown}` not found"),
                            serde_json::json!({ "rule_id": unknown }),
                        ));
                    }
                }
                let disabled_set: std::collections::BTreeSet<String> =
                    cfg.disabled_builtin_rules.into_iter().collect();
                stravia_core::project_features::FeatureOverride::Override(
                    stravia_core::project_features::ReversibleRedactionProjectOverride {
                        enabled: cfg.enabled,
                        disabled_builtin_rules: disabled_set.into_iter().collect(),
                        global_custom_rule_overrides: cfg.global_custom_rule_overrides,
                    },
                )
            }
        };

        overrides.reversible_redaction = normalized;
        self.projects_store()?
            .update_feature_overrides(project_id, overrides.to_json()?)
            .await?;
        self.finish_override(project_id).await
    }

    pub async fn project_credential_custom_rules(
        &self,
        project_id: &str,
    ) -> anyhow::Result<
        Result<
            Vec<stravia_credential_protection::CustomRule>,
            stravia_credential_protection::CustomRuleError,
        >,
    > {
        let _ = self.get_project(project_id).await?;
        Ok(self
            .gw
            .redaction
            .custom_rules
            .list_for_project(project_id)
            .await)
    }

    pub async fn create_project_credential_custom_rule(
        &self,
        project_id: &str,
        input: stravia_credential_protection::CustomRuleInput,
    ) -> anyhow::Result<
        Result<
            stravia_credential_protection::CustomRule,
            stravia_credential_protection::CustomRuleError,
        >,
    > {
        let _ = self.get_project(project_id).await?;
        Ok(self
            .gw
            .redaction
            .custom_rules
            .create_for_project(project_id, input)
            .await)
    }

    pub async fn update_project_credential_custom_rule(
        &self,
        project_id: &str,
        rule_id: &str,
        input: stravia_credential_protection::CustomRuleInput,
    ) -> anyhow::Result<
        Result<
            stravia_credential_protection::CustomRule,
            stravia_credential_protection::CustomRuleError,
        >,
    > {
        let _ = self.get_project(project_id).await?;
        Ok(self
            .gw
            .redaction
            .custom_rules
            .update_for_project(project_id, rule_id, input)
            .await)
    }

    pub async fn delete_project_credential_custom_rule(
        &self,
        project_id: &str,
        rule_id: &str,
    ) -> anyhow::Result<Result<(), stravia_credential_protection::CustomRuleError>> {
        let _ = self.get_project(project_id).await?;
        Ok(self
            .gw
            .redaction
            .custom_rules
            .delete_for_project(project_id, rule_id)
            .await)
    }

    pub async fn test_project_credential_protection(
        &self,
        project_id: &str,
        text: String,
    ) -> anyhow::Result<Vec<stravia_credential_protection::CredentialMatch>> {
        let _ = self.get_project(project_id).await?;
        Ok(self
            .gw
            .redaction
            .test_text_for_project(project_id, text)
            .await?)
    }
    pub(super) async fn resolve_project_id_for_api_key(
        &self,
        requested: Option<&str>,
    ) -> anyhow::Result<String> {
        let store = self.projects_store()?;
        if let Some(raw) = requested {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if store.get(trimmed).await?.is_none() {
                    return Err(AdminErrorKind::NotFound.error(
                        "PROJECT_NOT_FOUND",
                        &format!("project not found: {trimmed}"),
                        serde_json::json!({ "project_id": trimmed }),
                    ));
                }
                return Ok(trimmed.to_owned());
            }
        }
        if let Some(default_project) = store.get_default().await? {
            return Ok(default_project.id);
        }
        Ok(DEFAULT_PROJECT_ID.to_owned())
    }

    pub(super) fn projects_store(
        &self,
    ) -> anyhow::Result<&dyn stravia_core::storage::traits::ProjectStore> {
        self.gw
            .storage
            .projects()
            .context("selected storage backend does not support project management")
    }
}

fn validate_project_rpm_limit(value: Option<i32>) -> anyhow::Result<Option<i32>> {
    if value.is_some_and(|limit| limit <= 0) {
        anyhow::bail!("RPM limit must be a positive integer");
    }
    Ok(value)
}

fn override_error(code: &'static str, message: &str, params: Value) -> anyhow::Error {
    let kind = match code {
        "WEB_SEARCH_CONFIG_CONFLICT"
        | "WEB_SEARCH_CONFIG_UNAVAILABLE"
        | "WEB_SEARCH_ROUTE_UNAVAILABLE"
        | "MEDIA_UNDERSTANDING_CONFIG_UNAVAILABLE"
        | "MEDIA_UNDERSTANDING_MODEL_UNAVAILABLE"
        | "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE"
        | "MEDIA_UNDERSTANDING_THINKING_LEVEL_UNAVAILABLE" => AdminErrorKind::Conflict,
        _ => AdminErrorKind::Invalid,
    };
    kind.error(code, message, params)
}
