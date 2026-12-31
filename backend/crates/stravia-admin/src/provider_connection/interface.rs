use super::*;

pub(crate) enum ProviderSave {
    Catalog {
        input: CreateProvider,
        authorization_id: Option<String>,
    },
    Custom(CreateProvider),
    Update {
        provider_id: String,
        input: UpdateProvider,
    },
}

pub(crate) enum UpdatePurpose {
    Standalone,
    BeforeOAuthBinding,
}

pub(crate) enum ProviderReconnect {
    Start(ProviderReconnectStart),
    Callback(ProviderReconnectCallback),
}

pub(crate) enum ProviderReconnectStart {
    Authorization {
        candidate: Box<AuthSessionCandidate>,
        options: OAuthSessionStartOptions,
    },
    RefreshToken {
        candidate: Box<AuthSessionCandidate>,
        refresh_token: String,
    },
    Existing {
        provider_id: String,
    },
}

pub(crate) enum ProviderReconnectCallback {
    Complete {
        authorization_id: String,
        input: AuthCompletionInput,
    },
    Bind {
        provider_id: String,
        authorization_id: String,
    },
}

pub(crate) enum ProviderReconnectResult {
    Redirect(AuthSessionInitData),
    Ready(AuthSessionReadyData),
    Complete(AuthSessionStatusData),
    Provider(Provider),
    Status(ProviderOAuthStatusData),
}

pub(crate) struct ProviderConnection<'a> {
    admin: &'a AdminService,
}

impl<'a> ProviderConnection<'a> {
    pub(crate) fn new(admin: &'a AdminService) -> Self {
        Self { admin }
    }

    pub(crate) async fn catalog_choices(
        &self,
    ) -> stravia_core::provider_catalog::CatalogProviderList {
        let descriptors = self.admin.gw.vendor_plugins.descriptors();
        self.admin.gw.provider_catalog.providers(&descriptors).await
    }

    pub(crate) async fn requires_oauth_session(
        &self,
        input: &CreateProvider,
    ) -> anyhow::Result<bool> {
        match &input.source {
            ProviderSourceInput::Catalog {
                provider_id,
                channel_id,
                fingerprint,
                ..
            } => {
                let descriptors = self.admin.gw.vendor_plugins.descriptors();
                let (_, channel) = self
                    .admin
                    .gw
                    .provider_catalog
                    .resolve_channel(provider_id, channel_id, fingerprint, &descriptors)
                    .await?;
                Ok(channel.auth_mode == stravia_core::provider_catalog::CatalogAuthMode::OAuth)
            }
            ProviderSourceInput::Custom {
                vendor, channel, ..
            } => {
                let descriptor = self.admin.gw.vendor_plugins.descriptor(vendor)?;
                let channel = descriptor
                    .channels
                    .iter()
                    .find(|candidate| candidate.id == channel.as_str())
                    .ok_or_else(|| {
                        anyhow::anyhow!("Vendor `{vendor}` does not declare channel `{channel}`")
                    })?;
                Ok(channel.auth.is_some())
            }
        }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<Provider>> {
        self.admin.gw.storage.providers().list().await
    }

    pub(crate) async fn get(&self, provider_id: &str) -> anyhow::Result<Provider> {
        self.admin
            .gw
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_provider(provider_id)))
    }

    async fn synchronize_saved(&self, provider_id: &str) -> anyhow::Result<()> {
        let provider = self.get(provider_id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("provider vendor is missing"))?;
        self.admin
            .gw
            .vendor_plugins
            .synchronize_vendor(&self.admin.gw, vendor)
            .await
    }

    pub(crate) async fn update(
        &self,
        provider_id: &str,
        input: UpdateProvider,
        purpose: UpdatePurpose,
    ) -> anyhow::Result<Provider> {
        self.synchronize_saved(provider_id).await?;
        self.admin
            .update_provider_record(provider_id, input, purpose)
            .await
    }

    pub(crate) async fn save(&self, input: ProviderSave) -> anyhow::Result<Provider> {
        let (input, authorization_id) = match input {
            ProviderSave::Update { provider_id, input } => {
                return self
                    .update(&provider_id, input, UpdatePurpose::Standalone)
                    .await;
            }
            ProviderSave::Catalog {
                input,
                authorization_id,
            } => {
                anyhow::ensure!(
                    matches!(input.source, ProviderSourceInput::Catalog { .. }),
                    "Catalog Provider save requires a Catalog Entry"
                );
                (input, authorization_id)
            }
            ProviderSave::Custom(input) => {
                anyhow::ensure!(
                    matches!(input.source, ProviderSourceInput::Custom { .. }),
                    "custom Provider save requires custom connection input"
                );
                (input, None)
            }
        };
        let vendor = match &input.source {
            ProviderSourceInput::Catalog { provider_id, .. } => provider_id,
            ProviderSourceInput::Custom { vendor, .. } => vendor,
        };
        self.admin
            .gw
            .vendor_plugins
            .synchronize_vendor(&self.admin.gw, vendor)
            .await?;
        match authorization_id {
            Some(id) => {
                self.admin
                    .create_provider_with_oauth_session_record(&id, input)
                    .await
            }
            None => self.admin.create_provider_from_input(input).await,
        }
    }

    pub(crate) async fn delete(&self, provider_id: &str) -> anyhow::Result<()> {
        self.admin.delete_provider_record(provider_id).await
    }

    pub(crate) async fn reconnect(
        &self,
        input: ProviderReconnect,
    ) -> anyhow::Result<ProviderReconnectResult> {
        match &input {
            ProviderReconnect::Start(ProviderReconnectStart::Authorization {
                candidate, ..
            })
            | ProviderReconnect::Start(ProviderReconnectStart::RefreshToken {
                candidate, ..
            }) => {
                self.admin
                    .gw
                    .vendor_plugins
                    .synchronize_vendor(&self.admin.gw, &candidate.vendor_id)
                    .await?;
            }
            ProviderReconnect::Start(ProviderReconnectStart::Existing { provider_id }) => {
                self.synchronize_saved(provider_id).await?;
            }
            // Completion continues the component pinned by the original session.
            ProviderReconnect::Callback(_) => {}
        }
        match input {
            ProviderReconnect::Start(ProviderReconnectStart::Authorization {
                candidate,
                options,
            }) => self
                .admin
                .init_oauth_session_record(*candidate, options)
                .await
                .map(ProviderReconnectResult::Redirect),
            ProviderReconnect::Start(ProviderReconnectStart::RefreshToken {
                candidate,
                refresh_token,
            }) => self
                .admin
                .init_oauth_session_with_refresh_token_record(*candidate, refresh_token)
                .await
                .map(ProviderReconnectResult::Ready),
            ProviderReconnect::Start(ProviderReconnectStart::Existing { provider_id }) => self
                .admin
                .reconnect_provider_oauth_record(&provider_id)
                .await
                .map(ProviderReconnectResult::Status),
            ProviderReconnect::Callback(ProviderReconnectCallback::Complete {
                authorization_id,
                input,
            }) => self
                .admin
                .complete_oauth_session_record(&authorization_id, input)
                .await
                .map(ProviderReconnectResult::Complete),
            ProviderReconnect::Callback(ProviderReconnectCallback::Bind {
                provider_id,
                authorization_id,
            }) => self
                .admin
                .bind_provider_with_oauth_session_record(&provider_id, &authorization_id)
                .await
                .map(ProviderReconnectResult::Provider),
        }
    }
}

impl AdminService {
    pub async fn catalog_choices(&self) -> stravia_core::provider_catalog::CatalogProviderList {
        ProviderConnection::new(self).catalog_choices().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use serde_json::Map;
    use serde_json::json;

    use super::*;
    use stravia_core::config::GatewayConfig;
    use stravia_core::provider_models::CreateManualProviderModel;
    use stravia_core::storage::{DynStorage, MemoryStorage};

    async fn memory_gateway() -> anyhow::Result<(tempfile::TempDir, Gateway)> {
        let data_dir = tempfile::tempdir()?;
        let storage: DynStorage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..GatewayConfig::default()
            },
            storage,
        )
        .await?;
        Ok((data_dir, gateway))
    }

    #[tokio::test]
    async fn saving_a_custom_provider_persists_the_connection_without_testing_it()
    -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);

        let provider = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Custom Connection".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: None,
                    base_url: "http://127.0.0.1:9/v1/".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;

        assert_eq!(provider.name, "Custom Connection");
        assert_eq!(provider.protocol, "openai-compatible");
        assert_eq!(provider.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(provider.last_test_success, None);
        assert_eq!(providers.list().await?.len(), 1);
        assert_eq!(providers.get(&provider.id).await?.id, provider.id);
        Ok(())
    }

    #[tokio::test]
    async fn catalog_save_uses_the_selected_snapshot_and_preserves_an_override()
    -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let catalog = providers.catalog_choices().await;
        let openai = catalog
            .providers
            .iter()
            .find(|provider| provider.id == "openai")
            .expect("OpenAI Catalog Entry");
        let channel = openai
            .channels
            .iter()
            .find(|channel| channel.id == "default")
            .expect("OpenAI default channel");

        let provider = providers
            .save(ProviderSave::Catalog {
                input: CreateProvider {
                    name: None,
                    source: ProviderSourceInput::Catalog {
                        provider_id: openai.id.clone(),
                        channel_id: channel.id.clone(),
                        fingerprint: channel.fingerprint.clone(),
                        base_url_override: Some("https://proxy.example/v1/".into()),
                    },
                    credential: ProviderCredentialInput::ApiKey {
                        value: "test-key".into(),
                    },
                    vendor_options: Map::new(),
                    rpm_limit: None,
                    proxy_mode: "none".into(),
                },
                authorization_id: None,
            })
            .await?;

        assert_eq!(provider.vendor.as_deref(), Some("openai"));
        assert_eq!(provider.protocol, "openai-compatible");
        assert_eq!(provider.base_url, "https://proxy.example/v1");
        assert!(provider.models_source.is_none());
        Ok(())
    }

    // 占住随机回环端口但不监听，确保真实连接被拒；固定的 discard 端口可能被静默丢包。
    fn refused_endpoint() -> std::io::Result<tokio::net::TcpSocket> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
        Ok(socket)
    }

    #[tokio::test]
    async fn existing_test_records_connection_failure() -> anyhow::Result<()> {
        let endpoint = refused_endpoint()?;
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let original = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Original".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: format!("http://{}", endpoint.local_addr()?),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "test-key".into(),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;

        let result = admin
            .test_provider(&original.id, ProviderConnectionCheckInput::default())
            .await?;
        let ProviderConnectionCheckResult::Failed { stage, code, .. } = result else {
            panic!("an unreachable endpoint must not pass a local-only validation");
        };
        assert_eq!(stage, ConnectionCheckStage::Transport);
        assert_eq!(code, "connection_failed");
        assert_eq!(
            providers.get(&original.id).await?.last_test_success,
            Some(false)
        );

        Ok(())
    }

    #[tokio::test]
    async fn oauth_authorization_start_is_one_provider_operation() -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        stravia_core::plugin::test_support::install_test_fixture_vendor(
            &gateway,
            "management-core-test",
        )
        .await?;
        let admin = gateway.admin();
        let result = ProviderConnection::new(&admin)
            .reconnect(ProviderReconnect::Start(
                ProviderReconnectStart::Authorization {
                    candidate: Box::new(AuthSessionCandidate {
                        vendor_id: "fixture.core-test".into(),
                        channel: "oauth".into(),
                        provider_id: None,
                        base_url: "https://fixture.example/oauth".into(),
                        protocol: None,
                        options: BTreeMap::new(),
                        credentials: BTreeMap::new(),
                        proxy_mode: "none".into(),
                    }),
                    options: OAuthSessionStartOptions {
                        callback_mode: OAuthCallbackMode::Manual,
                        redirect_uri: "http://localhost:1457/auth/callback".into(),
                        listener_port: None,
                        fallback_reason: None,
                    },
                },
            ))
            .await?;

        let ProviderReconnectResult::Redirect(started) = result else {
            panic!("authorization start must return a redirect contract");
        };
        assert_eq!(started.vendor_id, "fixture.core-test");
        assert_eq!(started.channel, "oauth");
        assert!(!started.session_id.is_empty());
        assert!(started.auth_url.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn credential_validation_and_base_url_snapshot_apply_to_save_and_update()
    -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let invalid = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Invalid".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: "https://snapshot.example/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::Fields {
                    values: BTreeMap::from([("unknown".into(), json!("secret"))]),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await
            .expect_err("undeclared Vendor credential must be rejected");
        assert!(invalid.to_string().contains("credential"));

        let provider = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Snapshot".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: "https://snapshot.example/v1/".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::Fields {
                    values: BTreeMap::from([("apiKey".into(), json!("first"))]),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;
        let updated = providers
            .save(ProviderSave::Update {
                provider_id: provider.id,
                input: UpdateProvider {
                    adapter_credentials: Some(BTreeMap::from([("apiKey".into(), json!("second"))])),
                    ..UpdateProvider::default()
                },
            })
            .await?;
        assert_eq!(updated.base_url, "https://snapshot.example/v1");
        let preserved = providers
            .save(ProviderSave::Update {
                provider_id: updated.id.clone(),
                input: UpdateProvider {
                    adapter_credentials: Some(BTreeMap::from([(
                        "apiKey".into(),
                        Value::String(String::new()),
                    )])),
                    ..UpdateProvider::default()
                },
            })
            .await?;
        assert_eq!(preserved.id, updated.id);
        assert_eq!(
            admin
                .configured_provider_credential_fields(&preserved)
                .await?,
            vec!["apiKey"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn vendor_options_validate_against_declared_fields_and_persist() -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        stravia_core::plugin::test_support::install_test_fixture_vendor(
            &gateway,
            "management-core-test",
        )
        .await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let provider = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Fixture Options".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "fixture.core-test".into(),
                    channel: "default".into(),
                    protocol: Some("fixture-core-test".into()),
                    base_url: "https://fixture.example/api".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "sk-fixture".into(),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;
        assert_eq!(provider.vendor_options, r#"{"zdr":true}"#);

        // 未声明的 key 与类型不符的值都要被拒。
        for invalid in [
            Map::from_iter([("zdr".into(), json!("yes"))]),
            Map::from_iter([("fingerprintSalt".into(), json!("x"))]),
        ] {
            let error = providers
                .save(ProviderSave::Update {
                    provider_id: provider.id.clone(),
                    input: UpdateProvider {
                        vendor_options: Some(invalid),
                        ..UpdateProvider::default()
                    },
                })
                .await
                .expect_err("invalid vendor option must be rejected");
            assert!(!error.to_string().is_empty());
        }

        // 合法值持久化并回读;未提供时保持原值。
        let updated = providers
            .save(ProviderSave::Update {
                provider_id: provider.id.clone(),
                input: UpdateProvider {
                    vendor_options: Some(Map::from_iter([("zdr".into(), json!(false))])),
                    ..UpdateProvider::default()
                },
            })
            .await?;
        assert_eq!(updated.vendor_options, r#"{"zdr":false}"#);
        let touched_name = providers
            .save(ProviderSave::Update {
                provider_id: provider.id,
                input: UpdateProvider {
                    name: Some("CC Options 2".into()),
                    ..UpdateProvider::default()
                },
            })
            .await?;
        assert_eq!(touched_name.vendor_options, r#"{"zdr":false}"#);

        // 其它 vendor 不声明 option_fields,任何选项都必须被拒。
        let openai = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("OpenAI".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: "https://api.openai.com/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "sk-oai".into(),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;
        providers
            .save(ProviderSave::Update {
                provider_id: openai.id,
                input: UpdateProvider {
                    vendor_options: Some(Map::from_iter([("zdr".into(), json!(true))])),
                    ..UpdateProvider::default()
                },
            })
            .await
            .expect_err("undeclared vendor option must be rejected");
        Ok(())
    }

    fn draft_check_input(input: CreateProvider) -> ProviderConnectionCheckInput {
        let ProviderSourceInput::Custom {
            vendor,
            channel,
            protocol,
            base_url,
            ..
        } = input.source
        else {
            panic!("draft check fixture must be a custom connection");
        };
        let credentials = match input.credential {
            ProviderCredentialInput::ApiKey { value } => {
                BTreeMap::from([("apiKey".into(), json!(value))])
            }
            ProviderCredentialInput::SetupToken { value } => {
                BTreeMap::from([("setupToken".into(), json!(value))])
            }
            ProviderCredentialInput::Fields { values } => values,
            ProviderCredentialInput::None => BTreeMap::new(),
        };
        ProviderConnectionCheckInput {
            configuration: Some(ProviderConfigurationPreviewInput {
                provider_id: None,
                vendor_id: vendor,
                channel,
                protocol,
                base_url,
                options: input.vendor_options.into_iter().collect(),
                credentials,
            }),
            proxy_mode: Some(input.proxy_mode),
            authorization_id: None,
        }
    }

    #[tokio::test]
    async fn testing_a_candidate_does_not_save_the_provider() -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let endpoint = refused_endpoint()?;
        let input = CreateProvider {
            name: Some("Unsaved Candidate".into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai".into()),
                base_url: format!("http://{}", endpoint.local_addr()?),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Map::new(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        };

        let result = admin
            .test_provider("unsaved-candidate", draft_check_input(input))
            .await?;

        let ProviderConnectionCheckResult::Failed { stage, code, .. } = result else {
            panic!("an unreachable draft endpoint must not pass");
        };
        assert_eq!(stage, ConnectionCheckStage::Transport);
        assert_eq!(code, "connection_failed");
        assert!(providers.list().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn updating_a_provider_uses_the_save_contract() -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let providers = ProviderConnection::new(&admin);
        let provider = providers
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Before".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "test-key".into(),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;

        let updated = providers
            .save(ProviderSave::Update {
                provider_id: provider.id.clone(),
                input: UpdateProvider {
                    name: Some("After".into()),
                    ..UpdateProvider::default()
                },
            })
            .await?;

        assert_eq!(updated.id, provider.id);
        assert_eq!(updated.name, "After");
        assert_eq!(providers.get(&provider.id).await?.name, "After");
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_provider_removes_its_targets_and_routes_left_empty() -> anyhow::Result<()> {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let provider = ProviderConnection::new(&admin)
            .save(ProviderSave::Custom(CreateProvider {
                name: Some("Disposable Connection".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "openai".into(),
                    channel: "default".into(),
                    protocol: Some("openai".into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "test-key".into(),
                },
                vendor_options: Map::new(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            }))
            .await?;
        admin
            .create_manual_provider_model(
                &provider.id,
                "disposable-model",
                CreateManualProviderModel {
                    metadata: json!({
                        "id": "disposable-model",
                        "modalities": {"input": ["text"], "output": ["text"]},
                        "name": "Disposable Model"
                    }),
                    template_id: None,
                },
            )
            .await?;
        admin
            .bind_route(BindRouteInput::Provider {
                route_id: None,
                purpose: None,
                provider_id: provider.id.clone(),
                model: "disposable-model".into(),
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await?;

        ProviderConnection::new(&admin).delete(&provider.id).await?;

        assert!(admin.list_providers().await?.is_empty());
        assert!(admin.list_models().await?.is_empty());
        assert!(
            gateway
                .model_cache
                .load()
                .match_model("disposable-model")
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_primary_provider_keeps_a_route_with_a_fallback_target() -> anyhow::Result<()>
    {
        let (_data_dir, gateway) = memory_gateway().await?;
        let admin = gateway.admin();
        let save = |name: &str| CreateProvider {
            name: Some(name.into()),
            source: ProviderSourceInput::Custom {
                vendor: "openai".into(),
                channel: "default".into(),
                protocol: Some("openai".into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Map::new(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        };
        let primary = admin.create_provider(save("Primary Connection")).await?;
        let fallback = admin.create_provider(save("Fallback Connection")).await?;
        admin
            .create_manual_provider_model(
                &primary.id,
                "primary-model",
                CreateManualProviderModel {
                    metadata: json!({"id": "primary-model", "name": "Primary Model", "modalities": {"input": ["text"], "output": ["text"]}}),
                    template_id: None,
                },
            )
            .await?;
        admin
            .create_manual_provider_model(
                &fallback.id,
                "fallback-model",
                CreateManualProviderModel {
                    metadata: json!({"id": "fallback-model", "name": "Fallback Model", "modalities": {"input": ["text"], "output": ["text"]}}),
                    template_id: None,
                },
            )
            .await?;
        admin
            .create_model(CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
                model_id: "durable-route".into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![
                    CreateTarget {
                        provider_id: primary.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: "primary-model".into(),
                        enabled: true,
                        priority: Some(1),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                    CreateTarget {
                        provider_id: fallback.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: "fallback-model".into(),
                        enabled: true,
                        priority: Some(2),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    },
                ],
                default_thinking_level: None,
                billing: None,
            })
            .await?;

        ProviderConnection::new(&admin).delete(&primary.id).await?;

        let routes = admin.list_models().await?;
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0]
                .primary_target()
                .and_then(|target| target.provider_id().map(|id| id.as_str())),
            Some(fallback.id.as_str())
        );
        assert_eq!(
            routes[0]
                .primary_target()
                .and_then(|target| target.model().map(|m| m.as_str())),
            Some("fallback-model")
        );
        assert_eq!(routes[0].targets.len(), 1);
        assert_eq!(
            routes[0].targets[0].provider_id().unwrap().as_str(),
            fallback.id.as_str()
        );
        assert!(
            gateway
                .model_cache
                .load()
                .match_model("durable-route")
                .is_some()
        );
        Ok(())
    }
}
