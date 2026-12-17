use super::*;

impl AdminService {
    // ── API Keys ──

    pub async fn list_api_keys(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        self.api_keys_store()?.list().await
    }

    /// Search key names within a project (or globally) and count before applying the requested window.
    pub async fn query_api_keys(
        &self,
        project_id: Option<&str>,
        search: Option<&str>,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        anyhow::ensure!(limit != Some(0), "limit must be positive");
        let scope = project_id.map(str::trim);
        anyhow::ensure!(scope != Some(""), "project_id must not be empty");
        self.api_keys_store()?
            .query_keys(scope, search.unwrap_or_default().trim(), limit, offset)
            .await
    }

    /// Return one key, hiding keys outside the requested project as missing.
    pub async fn scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        self.find_scoped_api_key(id, scope)
            .await?
            .context("api key not found")
    }

    /// 缺失与越界都返回 None，保留实际存储错误，避免把暂时不可用误判为凭据失效。
    pub(super) async fn find_scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        Ok(self
            .api_keys_store()?
            .get(id)
            .await?
            .filter(|key| scope.is_none_or(|pid| pid.trim() == key.project_id)))
    }

    /// Return a key for global administration, or an error on missing key or storage failure.
    pub async fn get_api_key(&self, id: &str) -> anyhow::Result<ApiKeyWithBindings> {
        self.scoped_api_key(id, None).await
    }

    /// Create a key in the requested project. Reject conflicting ownership instead of falling back to the default.
    pub async fn create_scoped_api_key(
        &self,
        scope: Option<&str>,
        mut input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        if let Some(project_id) = scope.map(str::trim) {
            check_project_binding(project_id, input.project_id.as_deref())?;
            input.project_id = Some(project_id.to_owned());
        }
        self.create_api_key(input).await
    }

    /// Create globally, resolving omitted ownership to the default project.
    pub async fn create_api_key(&self, input: CreateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let name = normalize_name(&input.name, "api key name")?;
        let key = normalize_api_key(input.key)?;
        if let Some(key) = key.as_deref() {
            self.ensure_api_key_unique(None, key).await?;
        }
        let rpm_limit = validate_rpm_limit(input.rpm_limit)?;
        let expires_at = normalize_api_key_expiry(input.expires_at)?;
        let project_id = self
            .resolve_project_id_for_api_key(input.project_id.as_deref())
            .await?;
        self.ensure_api_key_name_unique(&project_id, None, &name)
            .await?;
        let result = self
            .api_keys_store()?
            .create(stravia_core::db::models::CreateApiKey {
                key,
                name,
                project_id: Some(project_id),
                rpm_limit,
                transparent_injection_enabled: input.transparent_injection_enabled,
                history_recall_enabled: input.history_recall_enabled,
                expires_at,
                spend_limit: input.spend_limit,
                spend_reset_policy: input.spend_reset_policy,
            })
            .await?;
        self.gw.principal_admission.set_limit(&result.id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(result)
    }

    /// Global edit; name collisions are checked against the destination project.
    pub async fn update_api_key(
        &self,
        id: &str,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        self.update_scoped_api_key(id, None, input).await
    }

    /// Check ownership under the same write lock as rebinding. Scoped edits cannot move a key.
    pub async fn update_scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let current = self.scoped_api_key(id, scope).await?;
        if scope.is_some() {
            check_project_binding(&current.project_id, input.project_id.as_deref())?;
        }
        let name = normalize_name(&input.name.unwrap_or(current.name), "api key name")?;
        let key = match input.key {
            Some(value) => {
                let key = normalize_api_key(Some(value))?.context("API key is required")?;
                self.ensure_api_key_unique(Some(id), &key).await?;
                Some(key)
            }
            None => None,
        };
        let rpm_limit = match input.rpm_limit {
            Some(value) => validate_rpm_limit(value)?,
            None => current.rpm_limit,
        };
        let is_enabled = input.is_enabled.unwrap_or(current.is_enabled);
        let transparent_injection_enabled = input
            .transparent_injection_enabled
            .unwrap_or(current.transparent_injection_enabled);
        let expires_at = match input.expires_at {
            Some(value) => Some(normalize_api_key_expiry(value)?),
            None => None,
        };
        let project_id = match input.project_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    anyhow::bail!("project_id must not be empty");
                }
                Some(self.resolve_project_id_for_api_key(Some(trimmed)).await?)
            }
            None => None,
        };
        self.ensure_api_key_name_unique(
            project_id.as_deref().unwrap_or(&current.project_id),
            Some(id),
            &name,
        )
        .await?;
        let result = self
            .api_keys_store()?
            .update(
                id,
                UpdateApiKey {
                    key,
                    name: Some(name),
                    project_id,
                    rpm_limit: Some(rpm_limit),
                    is_enabled: Some(is_enabled),
                    transparent_injection_enabled: Some(transparent_injection_enabled),
                    history_recall_enabled: input.history_recall_enabled,
                    expires_at,
                    spend_limit: input.spend_limit,
                    spend_reset_policy: input.spend_reset_policy,
                },
            )
            .await?;
        self.gw.principal_admission.set_limit(id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(result)
    }

    /// Reset spend only for a key still owned by the requested project.
    pub async fn reset_scoped_api_key_spend(
        &self,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<stravia_core::storage::traits::ApiKeySpend> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        if scope.is_some() {
            self.scoped_api_key(id, scope).await?;
        }
        self.reset_api_key_spend(id).await
    }

    /// Delete a key from the global management view.
    pub async fn delete_api_key(&self, id: &str) -> anyhow::Result<()> {
        self.delete_scoped_api_key(id, None).await
    }

    /// Refuse to delete a key that moved out of the requested project.
    pub async fn delete_scoped_api_key(&self, id: &str, scope: Option<&str>) -> anyhow::Result<()> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        if scope.is_some() {
            self.scoped_api_key(id, scope).await?;
        }
        self.api_keys_store()?.delete(id).await?;
        self.gw.principal_admission.remove_principal(id);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(())
    }
    async fn ensure_api_key_name_unique(
        &self,
        project_id: &str,
        exclude_id: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        if self
            .api_keys_store()?
            .exists_by_name(project_id, name, exclude_id)
            .await?
        {
            return Err(coded_error(
                "API_KEY_NAME_CONFLICT",
                &format!("api key name already exists: {name}"),
                serde_json::json!({ "name": name }),
            ));
        }
        Ok(())
    }

    async fn ensure_api_key_unique(
        &self,
        exclude_id: Option<&str>,
        key: &str,
    ) -> anyhow::Result<()> {
        if self
            .api_keys_store()?
            .exists_by_key(key, exclude_id)
            .await?
        {
            anyhow::bail!("API key already exists");
        }
        Ok(())
    }
    pub(super) fn api_keys_store(
        &self,
    ) -> anyhow::Result<&dyn stravia_core::storage::traits::ApiKeyStore> {
        self.gw
            .storage
            .api_keys()
            .context("selected storage backend does not support api key management")
    }
}

fn check_project_binding(scope: &str, requested: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !scope.is_empty() && requested.is_none_or(|id| id.trim() == scope),
        "project_id must match the current project"
    );
    Ok(())
}

fn validate_rpm_limit(value: Option<i32>) -> anyhow::Result<Option<i32>> {
    if value.is_some_and(|limit| limit <= 0) {
        anyhow::bail!("RPM limit must be a positive integer");
    }
    Ok(value)
}

fn normalize_api_key(value: Option<String>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        anyhow::bail!("API key must not be empty");
    }
    Ok(Some(value.to_owned()))
}

fn normalize_api_key_expiry(value: Option<String>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let parsed = super::auth_data::parse_datetime_utc(value)
        .context("invalid API key expiration; expected RFC 3339")?;
    Ok(Some(
        parsed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    ))
}

#[cfg(test)]
mod expiry_tests {
    use super::normalize_api_key_expiry;
    use crate::GatewayAdminExt;
    use stravia_core::Gateway;

    #[test]
    fn api_key_expiry_is_validated_and_normalized() {
        assert_eq!(
            normalize_api_key_expiry(Some("2030-01-02T03:04:05+08:00".into()))
                .expect("valid expiration")
                .as_deref(),
            Some("2030-01-01T19:04:05Z")
        );
        assert!(normalize_api_key_expiry(Some("not-a-date".into())).is_err());
        assert_eq!(
            normalize_api_key_expiry(Some("  ".into())).expect("empty clears expiration"),
            None
        );
    }

    #[tokio::test]
    async fn api_key_rpm_limit_crud_uses_nullable_tri_state() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();
        let created = admin
            .create_api_key(stravia_core::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "RPM test".into(),
                rpm_limit: None,
                expires_at: None,
                transparent_injection_enabled: false,
                history_recall_enabled: false,
                spend_limit: None,
                spend_reset_policy: None,
            })
            .await
            .expect("API key");
        assert_eq!(created.rpm_limit, None);

        let set = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: Some(Some(3)),
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("set RPM limit");
        assert_eq!(set.rpm_limit, Some(3));

        let preserved = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: None,
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("preserve RPM limit");
        assert_eq!(preserved.rpm_limit, Some(3));

        let cleared = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: Some(None),
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("clear RPM limit");
        assert_eq!(cleared.rpm_limit, None);

        for (name, rpm_limit) in [
            ("Invalid zero RPM", Some(0)),
            ("Invalid negative RPM", Some(-1)),
        ] {
            assert!(
                admin
                    .create_api_key(stravia_core::db::models::CreateApiKey {
                        project_id: None,
                        key: None,
                        name: name.into(),
                        rpm_limit,
                        expires_at: None,
                        transparent_injection_enabled: false,
                        history_recall_enabled: false,
                        spend_limit: None,
                        spend_reset_policy: None,
                    })
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn api_key_crud_accepts_custom_and_replacement_keys() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();

        let created = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "key": " custom-client-key ",
                    "name": "Custom key"
                }))
                .expect("custom API key input"),
            )
            .await
            .expect("create custom API key");
        assert_eq!(created.token, "custom-client-key");

        let updated = admin
            .update_api_key(
                &created.id,
                serde_json::from_value(serde_json::json!({
                    "key": "replacement-client-key"
                }))
                .expect("replacement API key input"),
            )
            .await
            .expect("replace API key");
        assert_eq!(updated.token, "replacement-client-key");

        let duplicate = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "key": "replacement-client-key",
                    "name": "Duplicate key"
                }))
                .expect("duplicate API key input"),
            )
            .await
            .expect_err("duplicate API key must be rejected");
        assert!(duplicate.to_string().contains("API key already exists"));
    }

    #[tokio::test]
    async fn history_recall_grant_never_follows_a_key_to_another_project() -> anyhow::Result<()> {
        use stravia_core::db::models::{CreateApiKey, CreateProject, UpdateApiKey};

        let data_dir = tempfile::tempdir()?;
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await?;
        let admin = gateway.admin();
        let project = admin
            .create_project(CreateProject {
                name: "Other project".into(),
                ..Default::default()
            })
            .await?;
        let key = admin
            .create_api_key(CreateApiKey {
                name: "Recall".into(),
                history_recall_enabled: true,
                ..Default::default()
            })
            .await?;
        assert!(key.history_recall_enabled);
        let auth = admin.gw.storage.auth().expect("auth store");
        let access = auth.find_api_key(&key.token).await?.expect("key by token");
        assert!(access.history_recall_enabled);

        for project_id in [None, Some(key.project_id.clone())] {
            let updated = admin
                .update_api_key(
                    &key.id,
                    UpdateApiKey {
                        project_id,
                        rpm_limit: Some(Some(10)),
                        ..Default::default()
                    },
                )
                .await?;
            assert!(updated.history_recall_enabled);
        }

        for (target, requested) in [(project.id, Some(true)), (key.project_id, None)] {
            let moved = admin
                .update_api_key(
                    &key.id,
                    UpdateApiKey {
                        project_id: Some(target.clone()),
                        history_recall_enabled: requested,
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(moved.project_id, target);
            assert!(!moved.history_recall_enabled);
            let access = auth.find_api_key_by_id(&key.id).await?.expect("key by id");
            assert_eq!(access.project_id, target);
            assert!(!access.history_recall_enabled);

            for enabled in [true, false, true] {
                let updated = admin
                    .update_api_key(
                        &key.id,
                        UpdateApiKey {
                            history_recall_enabled: Some(enabled),
                            ..Default::default()
                        },
                    )
                    .await?;
                assert_eq!(updated.history_recall_enabled, enabled);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn api_key_crud_uses_transparent_injection_without_capability_grants() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();

        let empty = admin
            .create_api_key(serde_json::from_value(serde_json::json!({ "name": "Empty" })).unwrap())
            .await
            .expect("create without injections");
        assert!(!empty.transparent_injection_enabled);
        assert!(!empty.history_recall_enabled);
        assert_eq!(
            empty.project_id,
            stravia_core::db::models::DEFAULT_PROJECT_ID
        );

        let project = admin
            .create_project(stravia_core::db::models::CreateProject {
                name: "Injection project".into(),
                ..Default::default()
            })
            .await
            .expect("project");
        let create = serde_json::from_value(serde_json::json!({
            "name": "Transparent injection",
            "project_id": project.id,
            "transparent_injection_enabled": true
        }))
        .expect("new API key contract");
        let created = admin.create_api_key(create).await.expect("API key");
        let created_json = serde_json::to_value(&created).expect("API key JSON");
        assert_eq!(created_json["transparent_injection_enabled"], true);
        assert_eq!(created_json["project_id"], project.id);

        for enabled in [false, true] {
            let updated = admin
                .update_api_key(
                    &created.id,
                    serde_json::from_value(serde_json::json!({
                        "transparent_injection_enabled": enabled
                    }))
                    .unwrap(),
                )
                .await
                .expect("toggle injection without changing project");
            assert_eq!(updated.project_id, project.id);
            assert_eq!(updated.transparent_injection_enabled, enabled);
            let stored = admin.get_api_key(&created.id).await.expect("stored key");
            assert_eq!(stored.transparent_injection_enabled, enabled);
        }

        for invalid in [serde_json::json!(["web_search"]), serde_json::json!("true")] {
            assert!(
                serde_json::from_value::<stravia_core::db::models::CreateApiKey>(
                    serde_json::json!({
                        "name": "Invalid", "transparent_injection_enabled": invalid
                    })
                )
                .is_err()
            );
            assert!(
                serde_json::from_value::<stravia_core::db::models::UpdateApiKey>(
                    serde_json::json!({
                        "transparent_injection_enabled": invalid
                    })
                )
                .is_err()
            );
        }

        for legacy_field in [
            "transparent_injections",
            "model_ids",
            "allow_all_models",
            "allow_web_research",
            "allow_media_understanding",
            "web_search_injection_enabled",
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
        ] {
            assert!(created_json.get(legacy_field).is_none());
            assert!(
                serde_json::from_value::<stravia_core::db::models::CreateApiKey>(
                    serde_json::json!({ "name": "Legacy", legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the create contract"
            );
            assert!(
                serde_json::from_value::<stravia_core::db::models::UpdateApiKey>(
                    serde_json::json!({ legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the update contract"
            );
        }
    }
}
