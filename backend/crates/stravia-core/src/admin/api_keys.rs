use super::*;

impl AdminService {
    // ── API Keys ──

    pub async fn list_api_keys(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        self.api_keys_store()?.list().await
    }

    pub async fn get_api_key(&self, id: &str) -> anyhow::Result<ApiKeyWithBindings> {
        self.api_keys_store()?
            .get(id)
            .await?
            .context("api key not found")
    }

    pub async fn create_api_key(&self, input: CreateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let _save = crate::rpm::CONFIG_WRITE.lock().await;
        let name = normalize_name(&input.name, "api key name")?;
        self.ensure_api_key_name_unique(None, &name).await?;
        let key = normalize_api_key(input.key)?;
        if let Some(key) = key.as_deref() {
            self.ensure_api_key_unique(None, key).await?;
        }
        let rpm_limit = validate_rpm_limit(input.rpm_limit)?;
        let expires_at = normalize_api_key_expiry(input.expires_at)?;
        let (allow_all_models, model_ids) =
            crate::storage::resolve_create_model_scope(input.allow_all_models, &input.model_ids)?;
        let result = self
            .api_keys_store()?
            .create(crate::db::models::CreateApiKey {
                key,
                name,
                rpm_limit,
                mcp_access_enabled: input.mcp_access_enabled,
                transparent_injection_enabled: input.transparent_injection_enabled,
                transparent_injections: input.transparent_injections,
                expires_at,
                allow_all_models: Some(allow_all_models),
                model_ids,
                spend_limit: input.spend_limit,
            })
            .await?;
        self.gw.principal_admission.set_limit(&result.id, rpm_limit);
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(result)
    }

    pub async fn update_api_key(
        &self,
        id: &str,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let _save = crate::rpm::CONFIG_WRITE.lock().await;
        let current = self
            .api_keys_store()?
            .get(id)
            .await?
            .context("api key not found")?;

        let name = normalize_name(&input.name.unwrap_or(current.name), "api key name")?;
        self.ensure_api_key_name_unique(Some(id), &name).await?;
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
        let mcp_access_enabled = input
            .mcp_access_enabled
            .unwrap_or(current.mcp_access_enabled);
        let transparent_injection_enabled = input
            .transparent_injection_enabled
            .unwrap_or(current.transparent_injection_enabled);
        let transparent_injections = input
            .transparent_injections
            .unwrap_or(current.transparent_injections);
        let expires_at = match input.expires_at {
            Some(value) => Some(normalize_api_key_expiry(value)?),
            None => None,
        };
        let (allow_all_models, model_ids) = crate::storage::resolve_update_model_scope(
            current.allow_all_models,
            input.allow_all_models,
            input.model_ids.as_deref(),
        )?;

        let result = self
            .api_keys_store()?
            .update(
                id,
                UpdateApiKey {
                    key,
                    name: Some(name),
                    rpm_limit: Some(rpm_limit),
                    is_enabled: Some(is_enabled),
                    mcp_access_enabled: Some(mcp_access_enabled),
                    transparent_injection_enabled: Some(transparent_injection_enabled),
                    transparent_injections: Some(transparent_injections),
                    expires_at,
                    allow_all_models: Some(allow_all_models),
                    model_ids,
                    spend_limit: input.spend_limit,
                },
            )
            .await?;
        self.gw.principal_admission.set_limit(id, rpm_limit);
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(result)
    }

    pub async fn delete_api_key(&self, id: &str) -> anyhow::Result<()> {
        let _save = crate::rpm::CONFIG_WRITE.lock().await;
        self.api_keys_store()?.delete(id).await?;
        self.gw.principal_admission.remove_principal(id);
        crate::storage::bump_config_epoch(self.gw.storage.settings()).await?;
        Ok(())
    }
    async fn ensure_api_key_name_unique(
        &self,
        exclude_id: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        if self
            .api_keys_store()?
            .exists_by_name(name, exclude_id)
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
    ) -> anyhow::Result<&dyn crate::storage::traits::ApiKeyStore> {
        self.gw
            .storage
            .api_keys()
            .context("selected storage backend does not support api key management")
    }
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
    use crate::Gateway;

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
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();
        let created = admin
            .create_api_key(crate::db::models::CreateApiKey {
                key: None,
                name: "RPM test".into(),
                rpm_limit: None,
                expires_at: None,
                mcp_access_enabled: false,
                transparent_injection_enabled: false,
                transparent_injections: Default::default(),
                allow_all_models: None,
                model_ids: Vec::new(),
                spend_limit: None,
            })
            .await
            .expect("API key");
        assert_eq!(created.rpm_limit, None);

        let set = admin
            .update_api_key(
                &created.id,
                crate::db::models::UpdateApiKey {
                    key: None,
                    name: None,
                    rpm_limit: Some(Some(3)),
                    is_enabled: None,
                    mcp_access_enabled: None,
                    transparent_injection_enabled: None,
                    transparent_injections: None,
                    expires_at: None,
                    allow_all_models: None,
                    model_ids: None,
                    spend_limit: None,
                },
            )
            .await
            .expect("set RPM limit");
        assert_eq!(set.rpm_limit, Some(3));

        let preserved = admin
            .update_api_key(
                &created.id,
                crate::db::models::UpdateApiKey {
                    key: None,
                    name: None,
                    rpm_limit: None,
                    is_enabled: None,
                    mcp_access_enabled: None,
                    transparent_injection_enabled: None,
                    transparent_injections: None,
                    expires_at: None,
                    allow_all_models: None,
                    model_ids: None,
                    spend_limit: None,
                },
            )
            .await
            .expect("preserve RPM limit");
        assert_eq!(preserved.rpm_limit, Some(3));

        let cleared = admin
            .update_api_key(
                &created.id,
                crate::db::models::UpdateApiKey {
                    key: None,
                    name: None,
                    rpm_limit: Some(None),
                    is_enabled: None,
                    mcp_access_enabled: None,
                    transparent_injection_enabled: None,
                    transparent_injections: None,
                    expires_at: None,
                    allow_all_models: None,
                    model_ids: None,
                    spend_limit: None,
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
                    .create_api_key(crate::db::models::CreateApiKey {
                        key: None,
                        name: name.into(),
                        rpm_limit,
                        expires_at: None,
                        mcp_access_enabled: false,
                        transparent_injection_enabled: false,
                        transparent_injections: Default::default(),
                        allow_all_models: None,
                        model_ids: Vec::new(),
                        spend_limit: None,
                    })
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn api_key_crud_accepts_custom_and_replacement_keys() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(crate::config::GatewayConfig {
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
    async fn api_key_crud_uses_transparent_injection_without_capability_grants() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(crate::config::GatewayConfig {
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
        assert_eq!(
            serde_json::to_value(&empty).unwrap()["transparent_injections"],
            serde_json::json!([])
        );

        let create = serde_json::from_value(serde_json::json!({
            "name": "Transparent injection",
            "transparent_injection_enabled": true,
            "transparent_injections": ["media_generation", "web_search", "media_understanding"],
            "model_ids": []
        }))
        .expect("new API key contract");
        let created = admin.create_api_key(create).await.expect("API key");
        let created_json = serde_json::to_value(&created).expect("API key JSON");
        assert_eq!(created_json["transparent_injection_enabled"], true);
        assert_eq!(
            created_json["transparent_injections"],
            serde_json::json!(["web_search", "media_understanding", "media_generation"])
        );
        for legacy_field in [
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
            "allow_web_research",
            "allow_media_understanding",
            "web_search_injection_enabled",
        ] {
            assert!(created_json.get(legacy_field).is_none());
        }

        let preserved = admin
            .update_api_key(
                &created.id,
                serde_json::from_value(serde_json::json!({
                    "transparent_injection_enabled": false
                }))
                .unwrap(),
            )
            .await
            .expect("preserve selections while disabled");
        let preserved_json = serde_json::to_value(&preserved).unwrap();
        assert_eq!(preserved_json["transparent_injection_enabled"], false);
        assert_eq!(
            preserved_json["transparent_injections"],
            created_json["transparent_injections"]
        );

        let updated = admin
            .update_api_key(
                &created.id,
                serde_json::from_value(serde_json::json!({
                    "transparent_injections": ["media_generation", "web_search"]
                }))
                .unwrap(),
            )
            .await
            .expect("replace selections");
        assert_eq!(
            serde_json::to_value(&updated).unwrap()["transparent_injections"],
            serde_json::json!(["web_search", "media_generation"])
        );
        let cleared = admin
            .update_api_key(
                &created.id,
                serde_json::from_value(serde_json::json!({
                    "transparent_injections": []
                }))
                .unwrap(),
            )
            .await
            .expect("clear selections");
        assert_eq!(
            serde_json::to_value(&cleared).unwrap()["transparent_injections"],
            serde_json::json!([])
        );

        for invalid in [
            serde_json::json!(["unknown"]),
            serde_json::json!(["web_search", "web_search"]),
            serde_json::json!(true),
        ] {
            let create_error =
                serde_json::from_value::<crate::db::models::CreateApiKey>(serde_json::json!({
                    "name": "Invalid", "transparent_injections": invalid
                }))
                .unwrap_err()
                .to_string();
            let update_error =
                serde_json::from_value::<crate::db::models::UpdateApiKey>(serde_json::json!({
                    "transparent_injections": invalid
                }))
                .unwrap_err()
                .to_string();
            for error in [create_error, update_error] {
                for allowed in ["web_search", "media_understanding", "media_generation"] {
                    assert!(error.contains(allowed), "{error} must list {allowed}");
                }
            }
        }

        for legacy_field in [
            "allow_web_research",
            "allow_media_understanding",
            "web_search_injection_enabled",
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
        ] {
            assert!(
                serde_json::from_value::<crate::db::models::CreateApiKey>(
                    serde_json::json!({ "name": "Legacy", legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the create contract"
            );
            assert!(
                serde_json::from_value::<crate::db::models::UpdateApiKey>(
                    serde_json::json!({ legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the update contract"
            );
        }
    }

    #[tokio::test]
    async fn api_key_model_scope_distinguishes_allow_all_from_empty_allowlist() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();
        let auth = gateway.storage.auth().expect("auth store");

        let zero_models = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "name": "Zero models key",
                    "allow_all_models": false,
                    "model_ids": []
                }))
                .expect("zero-model key input"),
            )
            .await
            .expect("create zero-model key");
        assert!(!zero_models.allow_all_models);
        assert!(zero_models.model_ids.is_empty());
        assert!(
            !auth
                .model_access_allowed(&zero_models.id, "any-route")
                .await
                .unwrap()
        );

        let unrestricted = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "name": "Unrestricted key",
                    "allow_all_models": true,
                    "model_ids": []
                }))
                .expect("unrestricted key input"),
            )
            .await
            .expect("create unrestricted key");
        assert!(unrestricted.allow_all_models);
        assert!(unrestricted.model_ids.is_empty());
        assert!(
            auth.model_access_allowed(&unrestricted.id, "any-route")
                .await
                .unwrap()
        );

        // Contradictory input is rejected on both create and update.
        assert!(
            admin
                .create_api_key(
                    serde_json::from_value(serde_json::json!({
                        "name": "Contradictory key",
                        "allow_all_models": true,
                        "model_ids": ["route-1"]
                    }))
                    .expect("contradictory create input"),
                )
                .await
                .is_err()
        );
        assert!(
            admin
                .update_api_key(
                    &zero_models.id,
                    serde_json::from_value(serde_json::json!({
                        "allow_all_models": true,
                        "model_ids": ["route-1"]
                    }))
                    .expect("contradictory update input"),
                )
                .await
                .is_err()
        );

        // Switching an unrestricted key to allow_all_models=false with empty model_ids denies access.
        let narrowed = admin
            .update_api_key(
                &unrestricted.id,
                serde_json::from_value(serde_json::json!({
                    "allow_all_models": false,
                    "model_ids": []
                }))
                .expect("narrow update"),
            )
            .await
            .expect("narrow key");
        assert!(!narrowed.allow_all_models);
        assert!(narrowed.model_ids.is_empty());
        assert!(
            !auth
                .model_access_allowed(&narrowed.id, "any-route")
                .await
                .unwrap()
        );

        // Sending model_ids=[] without allow_all_models on a restricted key must not escalate.
        let still_restricted = admin
            .update_api_key(
                &narrowed.id,
                serde_json::from_value(serde_json::json!({ "model_ids": [] })).unwrap(),
            )
            .await
            .expect("keep restricted");
        assert!(!still_restricted.allow_all_models);
        assert!(
            !auth
                .model_access_allowed(&still_restricted.id, "any-route")
                .await
                .unwrap()
        );

        // Switching back to allow_all_models=true restores unrestricted access.
        let widened = admin
            .update_api_key(
                &narrowed.id,
                serde_json::from_value(serde_json::json!({ "allow_all_models": true })).unwrap(),
            )
            .await
            .expect("widen key");
        assert!(widened.allow_all_models);
        assert!(widened.model_ids.is_empty());
        assert!(
            auth.model_access_allowed(&widened.id, "any-route")
                .await
                .unwrap()
        );
    }
}
