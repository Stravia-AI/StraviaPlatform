use super::*;
use crate::db::models::{CreateApiKey, CreateRoute, CreateTarget, UpdateRoute};
use stravia_runtime_contract::Principal;
use stravia_web_search::{ResolvedWebSearchBackend, SearchRunAuthorizer};

#[derive(Clone)]
struct Subscriber {
    name: &'static str,
    events: Arc<parking_lot::Mutex<Vec<&'static str>>>,
}

impl Subscriber {
    fn record(&self) -> anyhow::Result<()> {
        self.events.lock().push(self.name);
        anyhow::ensure!(self.name != "broken", "subscriber failed");
        Ok(())
    }
}

#[async_trait::async_trait]
impl ResourceLifecycleHook for Subscriber {
    async fn key_disabled(&self, _: &str) -> anyhow::Result<()> {
        self.record()
    }
    async fn key_deleted(&self, _: &str) -> anyhow::Result<()> {
        self.record()
    }
    async fn history_released(&self) -> anyhow::Result<()> {
        self.record()
    }
}

#[async_trait::async_trait]
impl WorkerDeleteGuard for Subscriber {
    async fn check_delete(&self, _: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        self.record()?;
        Ok(vec![ResourceBlocker::new(
            "resource", self.name, self.name, None,
        )])
    }
}

#[async_trait::async_trait]
impl ProjectLifecycleHook for Subscriber {
    async fn before_delete_project(&self, id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        self.check_delete(id).await
    }
    async fn on_project_deleted(&self, _: &str) -> anyhow::Result<()> {
        self.record()
    }
}

#[async_trait::async_trait]
impl MaintenanceSweepHook for Subscriber {
    async fn sweep_short_lived(&self, _: i64) -> anyhow::Result<()> {
        self.record()
    }
    async fn sweep_retention(&self, _: i64, _: Duration) -> anyhow::Result<()> {
        self.record()
    }
}

#[async_trait::async_trait]
impl GatewayExtension for Subscriber {
    async fn install(&self, _: &Gateway, ext: &mut GatewayExtensions) -> anyhow::Result<()> {
        ext.resource_lifecycle_hooks.push(Arc::new(self.clone()));
        ext.worker_delete_guards.push(Arc::new(self.clone()));
        ext.project_lifecycle_hooks.push(Arc::new(self.clone()));
        ext.maintenance_sweep_hooks.push(Arc::new(self.clone()));
        Ok(())
    }
}

#[tokio::test]
async fn subscriptions_keep_builder_and_extension_hooks_and_fail_closed() -> anyhow::Result<()> {
    let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let subscriber = |name| {
        Arc::new(Subscriber {
            name,
            events: events.clone(),
        })
    };
    for first in ["broken", "healthy"] {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway::builder(GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        })
        .extension(subscriber("second"))
        .worker_delete_guard(subscriber(first))
        .resource_lifecycle_hook(subscriber(first))
        .project_lifecycle_hook(subscriber(first))
        .maintenance_sweep_hook(subscriber(first))
        .extension(subscriber("third"))
        .build()
        .await?;
        let check = |failed| {
            assert_eq!(failed, first == "broken");
            assert_eq!(
                std::mem::take(&mut *events.lock()),
                [first, "second", "third"]
            );
        };
        let project = gateway.project_lifecycle_hook();
        check(project.before_delete_project("project").await.is_err());
        check(project.on_project_deleted("project").await.is_err());
        let maintenance = gateway.maintenance_sweep_hook();
        check(maintenance.sweep_short_lived(1).await.is_err());
        check(
            maintenance
                .sweep_retention(1, Duration::from_secs(60))
                .await
                .is_err(),
        );
        let notification = gateway
            .resource_lifecycle_hook()
            .unwrap()
            .history_released()
            .await;
        check(notification.is_err());
        let blockers = gateway.worker_delete_guard().check_delete("worker").await;
        check(blockers.is_err());
        if first == "broken" {
            assert_eq!(blockers.unwrap_err().to_string(), "subscriber failed");
        } else {
            assert_eq!(
                blockers?.into_iter().map(|b| b.id).collect::<Vec<_>>(),
                [first, "second", "third"]
            );
        }
        gateway.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn duplicate_authority_is_rejected_across_all_registration_paths() -> anyhow::Result<()> {
    struct Authority;
    #[async_trait::async_trait]
    impl GatewayExtension for Authority {
        async fn install(&self, _: &Gateway, ext: &mut GatewayExtensions) -> anyhow::Result<()> {
            ext.tool_catalog_provider =
                Some(Arc::new(crate::public_tools::BuiltinToolCatalogProvider));
            Ok(())
        }
    }
    for registrations in [[true, true], [true, false], [false, true], [false, false]] {
        let dir = tempfile::tempdir()?;
        let mut builder = Gateway::builder(GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        });
        for direct in registrations {
            builder = if direct {
                builder.tool_catalog_provider(Arc::new(
                    crate::public_tools::BuiltinToolCatalogProvider,
                ))
            } else {
                builder.extension(Arc::new(Authority))
            };
        }
        let error = builder.build().await.err().expect("duplicate provider");
        assert_eq!(error.downcast::<SlotConflict>()?.0, "tool_catalog_provider");
    }
    Ok(())
}

#[tokio::test]
async fn external_search_binding_uses_public_route_name_and_respects_enabled_state() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    let admin = gateway.admin();
    let provider = gateway
        .storage
        .providers()
        .create(crate::db::models::CreateProviderRecord {
            name: "Search binding fixture".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://example.com/v1".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "fixture-key".into(),
            adapter_credentials: r#"{"apiKey":"fixture-key"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Provider");
    admin
        .create_manual_provider_model(
            &provider.id,
            "fixture-model",
            crate::provider_models::CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "fixture-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await
        .expect("Provider Model");
    let draft = |model_id: String| CreateRoute {
        purpose: crate::db::models::RoutePurpose::Inference,
        model_id,
        display_name: None,
        balance: None,
        targets: vec![CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: "fixture-model".into(),
            enabled: true,
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        }],
        default_thinking_level: None,
        billing: None,
    };
    let model = admin
        .create_model(draft("search-original".into()))
        .await
        .expect("Model");
    let key = admin
        .create_api_key(CreateApiKey {
            project_id: None,
            key: None,
            name: "Search binding fixture".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key without inference model bindings");
    let principal = Principal::new(key.id);
    let authorizer = GatewayWebSearchAuthorizer {
        gateway: gateway.clone(),
    };

    authorizer
        .authorize(
            &principal,
            &ResolvedWebSearchBackend::External {
                route_id: "search-original".into(),
            },
        )
        .await
        .expect("External binding uses the public Route name");
    assert!(
        authorizer
            .authorize(
                &principal,
                &ResolvedWebSearchBackend::External {
                    route_id: model.id.as_str().into(),
                },
            )
            .await
            .is_err()
    );

    admin
        .update_model(
            "search-original",
            UpdateRoute {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("disable bound Route");
    assert_eq!(
        authorizer
            .authorize(
                &principal,
                &ResolvedWebSearchBackend::External {
                    route_id: "search-original".into(),
                },
            )
            .await
            .unwrap_err()
            .code,
        "authorization_failed"
    );
}
