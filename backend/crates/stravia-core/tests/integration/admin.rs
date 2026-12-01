use std::sync::Arc;

use async_trait::async_trait;
use stravia_core::Gateway;
use stravia_core::admin::{CopyProviderOptions, ProviderConfigurationPreviewInput};
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::*;
use stravia_core::provider_catalog::{CatalogError, CatalogSource, CatalogVersion};
use stravia_core::provider_models::{
    CreateManualProviderModel, NewProviderModelRecord, ProviderModelField, ProviderModelMetadata,
    ProviderModelPresence, ProviderModelSelectionPolicy, ProviderModelSourceKind,
    RestoreProviderModelSync, SnapshotState, SourceStamp, UpdateProviderModel,
    UpdateProviderModelSelection,
};
use stravia_core::storage::{MemoryStorage, Storage as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{Duration, timeout};

use uuid::Uuid;

use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

const FAR_FUTURE_RFC3339: &str = "2099-01-01T00:00:00Z";
const CODEX_RUNTIME_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENAI_SCOPE: &[u8] = br#"{
  "gpt-5.4": {
    "id": "gpt-5.4",
    "name": "GPT-5.4",
    "description": "Catalog snapshot description",
    "family": "gpt",
    "tool_call": true,
    "temperature": true,
    "modalities": { "input": ["text"], "output": ["text"] },
    "limit": { "context": 272000, "output": 128000 },
    "cost": { "input": 2.5, "output": 15.0 }
  }
}"#;

struct TestCatalogSource;

#[async_trait]
impl CatalogSource for TestCatalogSource {
    async fn fetch_version(&self) -> anyhow::Result<CatalogVersion> {
        Ok(CatalogVersion {
            revision: "bootstrap".to_string(),
            generated_at: "test".to_string(),
        })
    }

    async fn fetch_canonical_models(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("canonical index is not used by this test catalog")
    }

    async fn fetch_logo(&self, _provider_id: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("logos are not used by this test catalog")
    }

    async fn fetch_favicon(&self, _origin: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("favicons are not used by this test catalog")
    }
}

/// Provider scopes arrive through the base plugin's `sync-catalog` export and
/// land in the on-disk cache; tests seed the bootstrap revision directly so
/// scope reads stay offline.
fn seed_provider_scope(
    data_dir: &std::path::Path,
    provider_id: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let path = stravia_core::data_paths::DataPaths::new(data_dir)
        .catalog_root()
        .join("catalog/scopes/bootstrap")
        .join(format!("{provider_id}.json"));
    std::fs::create_dir_all(path.parent().expect("scope path has a parent"))?;
    std::fs::write(path, body)?;
    Ok(())
}

#[tokio::test]
async fn catalog_provider_creation_resolves_runtime_fields_in_core() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let catalog = gw.admin().catalog_choices().await;
    let openai = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "openai")
        .expect("built-in Catalog must contain OpenAI");
    let channel = openai
        .channels
        .iter()
        .find(|channel| channel.id == "default")
        .expect("OpenAI must expose the default channel");

    let provider = gw
        .admin()
        .create_provider(CreateProvider {
            name: None,
            source: ProviderSourceInput::Catalog {
                provider_id: openai.id.clone(),
                channel_id: channel.id.clone(),
                fingerprint: channel.fingerprint.clone(),
                base_url_override: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    assert_eq!(provider.name, "OpenAI");
    assert_eq!(provider.vendor.as_deref(), Some("openai"));
    assert_eq!(provider.protocol, "openai-compatible");
    assert_eq!(provider.base_url, "https://api.openai.com/v1");
    assert_eq!(provider.preset_key.as_deref(), Some("openai"));
    assert_eq!(provider.channel.as_deref(), Some("default"));
    assert!(provider.models_source.is_none());
    assert!(provider.api_key.is_empty());
    assert_eq!(provider.adapter_credentials, "{}");

    let stale = gw
        .admin()
        .create_provider(CreateProvider {
            name: Some("stale".to_string()),
            source: ProviderSourceInput::Catalog {
                provider_id: openai.id.clone(),
                channel_id: channel.id.clone(),
                fingerprint: "stale-fingerprint".to_string(),
                base_url_override: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".to_string(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        stale.downcast_ref::<CatalogError>(),
        Some(CatalogError::ChannelChanged { provider_id, channel_id })
            if provider_id == &openai.id && channel_id == &channel.id
    ));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn catalog_provider_creation_uses_declarative_cloud_configuration() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let groq = gw
        .admin()
        .create_provider(catalog_provider_input_for(&gw, "Groq catalog", "groq").await?)
        .await?;
    assert_eq!(groq.vendor.as_deref(), Some("groq"));
    assert_eq!(groq.preset_key.as_deref(), Some("groq"));
    assert_eq!(groq.base_url, "https://api.groq.com/openai/v1");

    let catalog = gw.admin().catalog_choices().await;
    let azure_choice = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "azure-cognitive-services")
        .expect("built-in Catalog must contain Azure Cognitive Services");
    let azure_channel = azure_choice
        .channels
        .iter()
        .find(|channel| channel.id == "default")
        .expect("Azure must expose its default channel");
    let azure_options = std::collections::BTreeMap::from([(
        "resourceName".to_string(),
        serde_json::Value::String("MyRes".to_string()),
    )]);
    let azure_credentials = std::collections::BTreeMap::from([(
        "apiKey".to_string(),
        serde_json::Value::String("k".to_string()),
    )]);
    let azure_preview = gw
        .admin()
        .preview_provider_configuration(ProviderConfigurationPreviewInput {
            provider_id: None,
            vendor_id: azure_choice.id.clone(),
            channel: azure_channel.id.clone(),
            protocol: None,
            base_url: String::new(),
            options: azure_options.clone(),
            credentials: azure_credentials.clone(),
        })
        .await?;
    assert!(azure_preview.issues.is_empty());
    assert_eq!(
        azure_preview.base_url,
        "https://myres.openai.azure.com/openai/v1"
    );

    let azure = gw
        .admin()
        .create_provider(CreateProvider {
            name: Some("Azure catalog".to_string()),
            source: ProviderSourceInput::Catalog {
                provider_id: azure_choice.id.clone(),
                channel_id: azure_channel.id.clone(),
                fingerprint: azure_channel.fingerprint.clone(),
                base_url_override: Some(azure_preview.base_url.clone()),
            },
            credential: ProviderCredentialInput::Fields {
                values: azure_credentials,
            },
            vendor_options: azure_options.into_iter().collect(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    assert_eq!(azure.vendor.as_deref(), Some("azure-cognitive-services"));
    assert_eq!(azure.base_url, azure_preview.base_url);
    assert_eq!(
        gw.admin()
            .configured_provider_credential_fields(&azure)
            .await?,
        vec!["apiKey".to_string()]
    );

    let azure = gw
        .admin()
        .update_provider(
            &azure.id,
            UpdateProvider {
                vendor_options: Some(
                    [("resourceName".to_string(), "next-resource".into())]
                        .into_iter()
                        .collect(),
                ),
                adapter_credentials: Some(std::collections::BTreeMap::from([(
                    "apiKey".to_string(),
                    "next-key".into(),
                )])),
                ..UpdateProvider::default()
            },
        )
        .await?;
    assert_eq!(azure.base_url, "https://myres.openai.azure.com/openai/v1");
    let updated_options: serde_json::Value = serde_json::from_str(&azure.vendor_options)?;
    assert_eq!(updated_options["resourceName"], "next-resource");
    let retained_preview = gw
        .admin()
        .preview_provider_configuration(ProviderConfigurationPreviewInput {
            provider_id: Some(azure.id.clone()),
            vendor_id: "azure-cognitive-services".to_string(),
            channel: "default".to_string(),
            protocol: None,
            base_url: azure.base_url.clone(),
            options: std::collections::BTreeMap::from([(
                "resourceName".to_string(),
                "next-resource".into(),
            )]),
            credentials: Default::default(),
        })
        .await?;
    assert_eq!(retained_preview.base_url, azure.base_url);
    assert!(
        retained_preview
            .network_permissions
            .iter()
            .any(|permission| {
                permission.connection_scoped
                    && permission.origin == "https://myres.openai.azure.com"
            })
    );
    assert!(
        retained_preview
            .network_permissions
            .iter()
            .all(|permission| !permission.origin.contains("next-resource"))
    );

    let azure = gw
        .admin()
        .update_provider(
            &azure.id,
            UpdateProvider {
                base_url: Some("https://azure-proxy.example.test/openai/v1".to_string()),
                vendor_options: Some(
                    [("resourceName".to_string(), "ignored-resource".into())]
                        .into_iter()
                        .collect(),
                ),
                ..UpdateProvider::default()
            },
        )
        .await?;
    assert_eq!(azure.base_url, "https://azure-proxy.example.test/openai/v1");
    let azure = gw
        .admin()
        .update_provider(
            &azure.id,
            UpdateProvider {
                vendor_options: Some(
                    [("resourceName".to_string(), "still-ignored".into())]
                        .into_iter()
                        .collect(),
                ),
                ..UpdateProvider::default()
            },
        )
        .await?;
    assert_eq!(azure.base_url, "https://azure-proxy.example.test/openai/v1");

    let sap_choice = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "sap-ai-core")
        .expect("built-in Catalog must contain SAP AI Core");
    let sap_channel = sap_choice
        .channels
        .iter()
        .find(|channel| channel.id == "default")
        .expect("SAP AI Core must expose its default channel");
    let sap_options = std::collections::BTreeMap::from([
        (
            "deploymentUrl".to_string(),
            "https://deployment.example.test/".into(),
        ),
        (
            "tokenUrl".to_string(),
            "https://auth.example.test/oauth/token".into(),
        ),
        ("resourceGroup".to_string(), "production".into()),
    ]);
    let sap_credentials = std::collections::BTreeMap::from([
        ("clientId".to_string(), "client-id".into()),
        ("clientSecret".to_string(), "client-secret".into()),
    ]);
    let sap_preview = gw
        .admin()
        .preview_provider_configuration(ProviderConfigurationPreviewInput {
            provider_id: None,
            vendor_id: sap_choice.id.clone(),
            channel: sap_channel.id.clone(),
            protocol: None,
            base_url: String::new(),
            options: sap_options.clone(),
            credentials: sap_credentials.clone(),
        })
        .await?;
    assert!(sap_preview.issues.is_empty());
    assert_eq!(sap_preview.base_url, "https://deployment.example.test");
    assert!(sap_preview.network_permissions.iter().any(|permission| {
        permission.configuration_field.as_deref() == Some("tokenUrl")
            && permission.origin == "https://auth.example.test"
    }));

    let sap = gw
        .admin()
        .create_provider(CreateProvider {
            name: Some("SAP AI Core catalog".to_string()),
            source: ProviderSourceInput::Catalog {
                provider_id: sap_choice.id.clone(),
                channel_id: sap_channel.id.clone(),
                fingerprint: sap_channel.fingerprint.clone(),
                base_url_override: Some(sap_preview.base_url),
            },
            credential: ProviderCredentialInput::Fields {
                values: sap_credentials,
            },
            vendor_options: sap_options.into_iter().collect(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    assert_eq!(sap.vendor.as_deref(), Some("sap-ai-core"));
    assert_eq!(sap.base_url, "https://deployment.example.test");
    let sap_options: serde_json::Value = serde_json::from_str(&sap.vendor_options)?;
    assert_eq!(sap_options["resourceGroup"], "production");
    assert_eq!(
        gw.admin()
            .configured_provider_credential_fields(&sap)
            .await?,
        vec!["clientId".to_string(), "clientSecret".to_string()]
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_configuration_preview_uses_real_cloudflare_validation() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let missing_fields = gw
        .admin()
        .preview_provider_configuration(ProviderConfigurationPreviewInput {
            provider_id: None,
            vendor_id: "cloudflare-ai-gateway".into(),
            channel: "default".into(),
            protocol: None,
            base_url: String::new(),
            options: Default::default(),
            credentials: std::collections::BTreeMap::from([(
                "apiToken".into(),
                "test-token".into(),
            )]),
        })
        .await?;
    for field in ["accountId", "gatewayId"] {
        assert!(
            missing_fields
                .issues
                .iter()
                .any(|issue| issue.field.as_deref() == Some(field))
        );
    }
    assert!(
        missing_fields
            .network_permissions
            .iter()
            .all(|permission| !permission.connection_scoped)
    );
    let preview = gw
        .admin()
        .preview_provider_configuration(ProviderConfigurationPreviewInput {
            provider_id: None,
            vendor_id: "cloudflare-ai-gateway".to_string(),
            channel: "default".to_string(),
            protocol: None,
            base_url: String::new(),
            options: std::collections::BTreeMap::from([
                ("accountId".to_string(), "account_1".into()),
                ("gatewayId".to_string(), "gateway_1".into()),
            ]),
            credentials: std::collections::BTreeMap::from([(
                "apiToken".to_string(),
                "test-token".into(),
            )]),
        })
        .await?;

    assert!(preview.issues.is_empty());
    assert_eq!(
        preview.base_url,
        "https://gateway.ai.cloudflare.com/v1/account_1/gateway_1/compat"
    );
    assert!(preview.network_permissions.iter().any(|permission| {
        permission.connection_scoped && permission.origin == "https://gateway.ai.cloudflare.com"
    }));
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn synced_records_follow_upstream_reasoning_efforts() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let mut scope: serde_json::Value = serde_json::from_slice(OPENAI_SCOPE)?;
    // context 与 modalities 已构成完整规格，无 effort 不得推测档位。
    // MiniMax discovery fetches live image schemas; Groq consumes the seeded catalog offline.
    seed_provider_scope(data_dir.path(), "groq", &serde_json::to_vec(&scope)?)?;
    let provider = gw
        .admin()
        .create_provider(catalog_provider_input_for(&gw, "spec-provider", "groq").await?)
        .await?;
    gw.admin().sync_provider_models(&provider.id).await?;
    let imported = gw
        .admin()
        .get_provider_model(&provider.id, "gpt-5.4")
        .await?;
    assert!(imported.metadata.reasoning_efforts.is_none());

    scope["gpt-5.4"]["reasoning_efforts"] = serde_json::json!(["low", "high", "max"]);
    seed_provider_scope(data_dir.path(), "groq", &serde_json::to_vec(&scope)?)?;
    gw.admin().sync_provider_models(&provider.id).await?;

    let refreshed = gw
        .admin()
        .get_provider_model(&provider.id, "gpt-5.4")
        .await?;
    assert_eq!(
        refreshed.metadata.reasoning_efforts,
        Some(vec!["low".into(), "high".into(), "max".into()])
    );
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn provider_models_persist_direct_edits_and_cost_rules() -> anyhow::Result<()> {
    use stravia_core::thinking::ThinkingMappingSource;
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let (data_dir, gw) = build_gateway().await?;
    let mut scope: serde_json::Value = serde_json::from_slice(OPENAI_SCOPE)?;
    scope["gpt-5.4"]["reasoning_efforts"] = serde_json::json!(["none", "low", "max"]);
    seed_provider_scope(data_dir.path(), "groq", &serde_json::to_vec(&scope)?)?;
    let provider = gw
        .admin()
        .create_provider(catalog_provider_input_for(&gw, "snapshot-provider", "groq").await?)
        .await?;

    let synced = gw.admin().sync_provider_models(&provider.id).await?;
    assert!(synced.added > 0);
    let listed = gw.admin().list_provider_models(&provider.id).await?;
    let model = listed.models.first().expect("persisted catalog model");
    let original = gw
        .admin()
        .get_provider_model(&provider.id, &model.id)
        .await?;
    let changes = std::collections::BTreeMap::from([
        (
            "description".to_string(),
            serde_json::json!("Locally curated description"),
        ),
        ("limit.context".to_string(), serde_json::json!(256 * 1024)),
        (
            "reasoning_efforts".to_string(),
            serde_json::json!(["none", "low", "medium", "high", "xhigh"]),
        ),
        (
            "cost.input".to_string(),
            serde_json::json!({"amount": "0.123456789012345678", "currency": "usd"}),
        ),
        (
            "cost.output".to_string(),
            serde_json::json!({"amount": "2.5", "currency": "usd"}),
        ),
        (
            "cost.tiers".to_string(),
            serde_json::json!({
                "currency": "usd",
                "tiers": [{"threshold": 200000, "prices": {"input": "0.25", "output": "5"}}]
            }),
        ),
    ]);
    let updated = gw
        .admin()
        .update_provider_model(
            &provider.id,
            &model.id,
            UpdateProviderModel {
                changes: changes.clone(),
                revision: original.revision,
            },
        )
        .await?;
    assert_eq!(
        updated.metadata.description.as_deref(),
        Some("Locally curated description")
    );
    let stored = gw
        .storage
        .provider_models()
        .get(&provider.id, &model.id)
        .await?
        .expect("stored Provider Model");
    assert_eq!(
        stored
            .metadata
            .cost
            .as_ref()
            .and_then(|cost| cost.prices.input)
            .map(|value| value.to_string())
            .as_deref(),
        Some("0.123456789012345678")
    );
    assert_eq!(stored.cost_rules.len(), 1);
    assert_eq!(stored.cost_rules[0].threshold_tokens, 200_000);
    assert!(matches!(
        stored.snapshot_state,
        SnapshotState::Imported {
            source: SourceStamp::ProviderCatalog { .. },
            ..
        }
    ));
    assert!(stored.source_metadata.is_some());
    for field in [
        ProviderModelField::Description,
        ProviderModelField::LimitContext,
        ProviderModelField::ReasoningEfforts,
        ProviderModelField::CostInput,
        ProviderModelField::CostOutput,
        ProviderModelField::CostTiers,
    ] {
        assert!(
            stored.snapshot_state.pinned().contains(&field),
            "{field} must be pinned after an explicit edit"
        );
    }

    let synced_again = gw.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(synced_again.added, 0);
    let frozen = gw
        .admin()
        .get_provider_model(&provider.id, &model.id)
        .await?;
    assert_eq!(
        frozen.metadata.description.as_deref(),
        Some("Locally curated description")
    );
    assert_eq!(
        frozen
            .metadata
            .limit
            .as_ref()
            .and_then(|limit| limit.context),
        Some(256 * 1024)
    );
    assert!(matches!(
        frozen.snapshot_state,
        SnapshotState::Imported { .. }
    ));
    assert_eq!(
        frozen.pinned_fields,
        vec![
            ProviderModelField::Description,
            ProviderModelField::LimitContext,
            ProviderModelField::ReasoningEfforts,
            ProviderModelField::CostInput,
            ProviderModelField::CostOutput,
            ProviderModelField::CostTiers,
        ]
    );

    let stale = gw
        .admin()
        .update_provider_model(
            &provider.id,
            &model.id,
            UpdateProviderModel {
                changes,
                revision: original.revision,
            },
        )
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("PROVIDER_MODEL_CONFLICT"));

    let disabled = gw
        .admin()
        .update_provider_model_selection(
            &provider.id,
            &model.id,
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceDisabled,
                revision: frozen.revision,
            },
        )
        .await?;
    assert!(!disabled.available);
    let enabled = gw
        .admin()
        .update_provider_model_selection(
            &provider.id,
            &model.id,
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceEnabled,
                revision: disabled.revision,
            },
        )
        .await?;
    assert!(enabled.available);

    let mut saved_targets = Vec::new();
    for (route_id, is_enabled) in [("snapshot-active", true), ("snapshot-disabled", false)] {
        let route = gw
            .admin()
            .create_model(CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
                model_id: route_id.into(),
                display_name: None,
                balance: None,
                targets: vec![CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: model.id.clone(),
                    enabled: true,
                    priority: Some(17),
                    first_token_timeout_ms: Some(31_000),
                    target_retry_budget: Some(3),
                    target_cooldown_ms: Some(42_000),
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }],
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        let mut mappings = route.targets[0].thinking_level_map.clone();
        mappings
            .iter_mut()
            .find(|row| row.level == ThinkingLevel::High)
            .expect("high mapping")
            .control = TargetThinkingControl::Effort {
            value: "low".into(),
        };
        let route = gw
            .admin()
            .update_model(
                route_id,
                UpdateRoute {
                    is_enabled: Some(is_enabled),
                    targets: Some(vec![CreateTarget {
                        provider_id: provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: model.id.clone(),
                        enabled: true,
                        priority: Some(17),
                        first_token_timeout_ms: Some(31_000),
                        target_retry_budget: Some(3),
                        target_cooldown_ms: Some(42_000),
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: mappings,
                    }]),
                    ..Default::default()
                },
            )
            .await?;
        saved_targets.push((route_id, route.targets[0].clone()));
    }

    assert!(
        gw.model_cache
            .read()
            .await
            .match_model("snapshot-active")
            .expect("active Route before restore")
            .supported_thinking_levels
            .contains(&ThinkingLevel::Medium)
    );
    let restored = gw
        .admin()
        .restore_provider_model_sync(
            &provider.id,
            &model.id,
            RestoreProviderModelSync {
                revision: enabled.revision,
                fields: vec!["description".into(), "reasoning_efforts".into()],
            },
        )
        .await?;
    assert_ne!(
        restored.metadata.description.as_deref(),
        Some("Locally curated description")
    );
    assert!(matches!(
        restored.snapshot_state,
        SnapshotState::Imported {
            source: SourceStamp::ProviderCatalog { .. },
            ..
        }
    ));
    let routes = gw.admin().list_models().await?;
    for (route_id, previous) in saved_targets {
        let route = routes
            .iter()
            .find(|route| route.model_id == route_id)
            .expect("existing Route");
        let target = &route.targets[0];
        assert_eq!(target.id, previous.id);
        assert_eq!(target.priority, previous.priority);
        assert_eq!(
            target.first_token_timeout_ms,
            previous.first_token_timeout_ms
        );
        assert_eq!(target.target_retry_budget, previous.target_retry_budget);
        assert_eq!(target.target_cooldown_ms, previous.target_cooldown_ms);
        let medium = target
            .thinking_level_map
            .iter()
            .find(|row| row.level == ThinkingLevel::Medium)
            .expect("medium mapping");
        assert_eq!(medium.source, ThinkingMappingSource::Generated);
        assert_eq!(medium.control, TargetThinkingControl::Hidden);
        let high = target
            .thinking_level_map
            .iter()
            .find(|row| row.level == ThinkingLevel::High)
            .expect("high mapping");
        assert_eq!(high.source, ThinkingMappingSource::Overridden);
        assert_eq!(
            high.control,
            TargetThinkingControl::Effort {
                value: "low".into()
            }
        );
    }
    {
        let runtime = gw.model_cache.read().await;
        let route = runtime
            .match_model("snapshot-active")
            .expect("new requests can resolve the active Route");
        assert!(
            !route
                .supported_thinking_levels
                .contains(&ThinkingLevel::Medium),
            "restore must publish the complete runtime configuration before returning"
        );
        assert!(runtime.match_model("snapshot-disabled").is_none());
    }
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn manual_provider_models_are_partial_and_do_not_mutate_routes() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .admin()
        .create_provider(catalog_provider_input(&gw, "manual-model-provider").await?)
        .await?;
    let prepared = gw
        .admin()
        .prepare_provider_model(&provider.id, "private/model", None)
        .await?;
    assert_eq!(prepared.id, "private/model");
    assert!(prepared.metadata.description.is_none());

    let prepared_by_id = gw
        .admin()
        .prepare_provider_model(&provider.id, "glm-5.1", None)
        .await?;
    assert_eq!(prepared_by_id.id, "glm-5.1");
    assert_eq!(prepared_by_id.metadata.name.as_deref(), Some("GLM-5.1"));
    assert_eq!(prepared_by_id.metadata.family.as_deref(), Some("glm"));
    assert_eq!(
        prepared_by_id
            .metadata
            .limit
            .as_ref()
            .map(|limit| limit.context),
        Some(Some(200_000))
    );

    let prepared_template = gw
        .admin()
        .prepare_provider_model(
            &provider.id,
            "provider-gpt-3.5",
            Some("openai/gpt-3.5-turbo"),
        )
        .await?;
    assert_eq!(prepared_template.id, "provider-gpt-3.5");
    assert_eq!(
        prepared_template.metadata.description.as_deref(),
        Some("Compact GPT model for low-latency assistance and high-volume workloads")
    );
    assert_eq!(prepared_template.metadata.family.as_deref(), Some("gpt"));
    assert_eq!(
        prepared_template.extensions["benchmarks"][0]["name"],
        "Artificial Analysis Coding Index"
    );

    let missing_template = gw
        .admin()
        .prepare_provider_model(
            &provider.id,
            "private/unknown",
            Some("openai/not-in-catalog"),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        missing_template.downcast_ref::<CatalogError>(),
        Some(CatalogError::ModelNotFound { id }) if id == "openai/not-in-catalog"
    ));

    let mut curated = prepared_template.metadata.to_value()?;
    curated["description"] = serde_json::json!("Manually curated from template");
    let from_template = gw
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "provider-gpt-3.5",
            CreateManualProviderModel {
                metadata: curated,
                template_id: Some("openai/gpt-3.5-turbo".into()),
            },
        )
        .await?;
    assert_eq!(
        from_template.metadata.description.as_deref(),
        Some("Manually curated from template")
    );
    assert_eq!(from_template.snapshot_state, SnapshotState::Local);
    assert!(from_template.restorable_fields.is_empty());
    let invalid_source = gw
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "private/invalid-template",
            CreateManualProviderModel {
                metadata: serde_json::json!({"id":"private/invalid-template"}),
                template_id: Some("openai/not-in-catalog".into()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        invalid_source.downcast_ref::<CatalogError>(),
        Some(CatalogError::ModelNotFound { .. })
    ));
    assert!(
        gw.storage
            .provider_models()
            .get(&provider.id, "private/invalid-template")
            .await?
            .is_none()
    );

    let created = gw
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "private/model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "private/model",
                    "name": "Private Model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["none", "low", "medium", "high", "xhigh"],
                    "vendor_extension": {"mode": "private"},
                }),
                template_id: None,
            },
        )
        .await?;
    assert_eq!(created.metadata.name.as_deref(), Some("Private Model"));
    assert_eq!(created.snapshot_state, SnapshotState::Local);
    assert_eq!(created.extensions["vendor_extension"]["mode"], "private");

    let route = gw
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "private-route".to_string(),
            display_name: None,
            balance: Some("traffic_equalization".to_string()),
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "private/model".to_string(),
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
        })
        .await?;
    gw.admin()
        .delete_manual_provider_model(&provider.id, "private/model")
        .await?;
    assert!(
        gw.admin()
            .list_models()
            .await?
            .iter()
            .any(|model| model.id == route.id)
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn discovered_models_are_persisted_and_enriched_without_expanding_ids() -> anyhow::Result<()>
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        let body = serde_json::json!({
            "models": [
                {"slug": "gpt-5.4", "visibility": "list"},
                {"slug": "endpoint-only-model", "visibility": "list"},
                {"slug": "gpt-5.6-sol-wm", "visibility": "hide"}
            ]
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        anyhow::Ok(())
    });

    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "dynamic-catalog-provider".to_string(),
            vendor: Some("openai".to_string()),
            protocol: "open-responses".to_string(),
            base_url: format!("http://{address}"),
            preset_key: Some("openai".to_string()),
            channel: Some("default".to_string()),
            models_source: Some(format!("http://{address}/models")),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"api_key":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let summary = gw.admin().sync_provider_models(&provider.id).await?;
    server.await??;
    assert_eq!(summary.added, 2);
    let models = gw.admin().list_provider_models(&provider.id).await?;
    assert_eq!(models.models.len(), 2);
    let known = gw
        .admin()
        .get_provider_model(&provider.id, "gpt-5.4")
        .await?;
    assert_ne!(known.metadata.name.as_deref(), Some("gpt-5.4"));
    let endpoint_only = gw
        .admin()
        .get_provider_model(&provider.id, "endpoint-only-model")
        .await?;
    assert_eq!(
        endpoint_only.metadata.name.as_deref(),
        Some("endpoint-only-model")
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn custom_provider_sync_applies_unique_canonical_templates() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        let body = serde_json::json!({
            "data": [
                {"id": "glm-5.1"},
                {"id": "unknown-local-model"}
            ]
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        anyhow::Ok(())
    });

    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "custom-canonical-sync".to_string(),
            vendor: Some("custom".to_string()),
            protocol: "openai-compatible".to_string(),
            base_url: format!("http://{address}/v1"),
            preset_key: None,
            channel: Some("default".to_string()),
            models_source: Some(format!("http://{address}/v1/models")),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"apiKey":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let summary = gw.admin().sync_provider_models(&provider.id).await?;
    server.await??;
    assert_eq!(summary.added, 2);

    let glm = gw
        .admin()
        .get_provider_model(&provider.id, "glm-5.1")
        .await?;
    assert_eq!(glm.metadata.name.as_deref(), Some("GLM-5.1"));
    assert_eq!(glm.metadata.family.as_deref(), Some("glm"));
    assert_eq!(
        glm.metadata.limit.as_ref().and_then(|limit| limit.context),
        Some(200_000)
    );
    assert!(glm.pinned_fields.is_empty());
    assert!(glm.restorable_fields.is_empty());

    let unknown = gw
        .admin()
        .get_provider_model(&provider.id, "unknown-local-model")
        .await?;
    assert_eq!(
        unknown.metadata.name.as_deref(),
        Some("unknown-local-model")
    );
    assert_eq!(unknown.snapshot_state, SnapshotState::Unregistered);
    assert!(unknown.metadata.limit.is_none());
    let modalities = unknown.metadata.modalities.expect("text modality fallback");
    assert_eq!(modalities.input, ["text"]);
    assert_eq!(modalities.output, ["text"]);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn custom_provider_resync_fills_bare_discovered_canonical_templates() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        let body = r#"{"data":[{"id":"glm-5.1"},{"id":"legacy-unmatched"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        anyhow::Ok(())
    });

    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "custom-canonical-resync".to_string(),
            vendor: Some("custom".to_string()),
            protocol: "openai-compatible".to_string(),
            base_url: format!("http://{address}/v1"),
            preset_key: None,
            channel: Some("default".to_string()),
            models_source: Some(format!("http://{address}/v1/models")),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"apiKey":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    gw.storage
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id: "glm-5.1".to_string(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata {
                    limit: Some(stravia_core::provider_models::ModelLimit {
                        context: Some(256 * 1024),
                    }),
                    reasoning_efforts: Some(vec!["low".into(), "high".into()]),
                    ..ProviderModelMetadata::bare("glm-5.1")
                },
            },
            None,
        )
        .await?;
    gw.storage
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id: "legacy-unmatched".to_string(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Local,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata {
                    id: Some("legacy-unmatched".to_string()),
                    name: Some("legacy-unmatched".to_string()),
                    ..ProviderModelMetadata::default()
                },
            },
            None,
        )
        .await?;

    let listed = gw
        .admin()
        .get_provider_model(&provider.id, "glm-5.1")
        .await?;
    assert_eq!(listed.snapshot_state, SnapshotState::Unregistered);
    assert_eq!(
        listed
            .metadata
            .limit
            .as_ref()
            .and_then(|limit| limit.context),
        Some(256 * 1024)
    );

    let summary = gw.admin().sync_provider_models(&provider.id).await?;
    server.await??;
    assert_eq!(summary.added, 0);

    let filled = gw
        .admin()
        .get_provider_model(&provider.id, "glm-5.1")
        .await?;
    assert_eq!(filled.metadata.name.as_deref(), Some("GLM-5.1"));
    assert_eq!(
        filled
            .metadata
            .limit
            .as_ref()
            .and_then(|limit| limit.context),
        Some(200_000)
    );
    assert!(matches!(
        filled.snapshot_state,
        SnapshotState::Imported {
            source: SourceStamp::Canonical { .. },
            ..
        }
    ));

    // Legacy edited identity-only metadata is not inferred to be unregistered.
    let upgraded = gw
        .admin()
        .get_provider_model(&provider.id, "legacy-unmatched")
        .await?;
    assert_eq!(upgraded.snapshot_state, SnapshotState::Local);
    assert!(upgraded.metadata.limit.is_none());
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn copy_provider_creates_disabled_provider_with_copy_suffix() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let original = gw
        .admin()
        .create_provider(api_key_provider_input("source-provider"))
        .await?;

    let copied = gw.admin().copy_provider(&original.id).await?;

    assert_ne!(copied.id, original.id);
    assert_eq!(copied.name, "source-provider_Copy");
    assert_eq!(copied.vendor, original.vendor);
    assert_eq!(copied.protocol, original.protocol);
    assert_eq!(copied.base_url, original.base_url);
    assert_eq!(copied.preset_key, original.preset_key);
    assert_eq!(copied.channel, original.channel);
    assert_eq!(copied.models_source, original.models_source);
    assert_eq!(copied.static_models, original.static_models);
    assert_eq!(copied.api_key, original.api_key);
    assert_eq!(copied.auth_mode, original.auth_mode);
    assert_eq!(copied.proxy_mode, original.proxy_mode);
    assert!(original.is_enabled);
    assert!(!copied.is_enabled);

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn upgraded_cloud_provider_can_be_edited_and_copied_with_separated_fields()
-> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let original = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "upgraded-azure".into(),
            vendor: Some("azure".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://legacy-resource.openai.azure.com/openai/v1".into(),
            preset_key: Some("azure".into()),
            channel: Some("default".into()),
            models_source: Some("catalog".into()),
            static_models: None,
            api_key: "fixture-secret".into(),
            adapter_credentials: r#"{"apiKey":"fixture-secret"}"#.into(),
            vendor_options:
                r#"{"apiVersion":"2025-04-01-preview","resourceName":"legacy-resource"}"#.into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    let updated = gw
        .admin()
        .update_provider(
            &original.id,
            UpdateProvider {
                name: Some("edited-upgraded-azure".into()),
                ..UpdateProvider::default()
            },
        )
        .await?;
    let copied = gw.admin().copy_provider(&updated.id).await?;

    assert_eq!(updated.name, "edited-upgraded-azure");
    assert_eq!(copied.name, "edited-upgraded-azure_Copy");
    assert!(!copied.is_enabled);
    for provider in [&updated, &copied] {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&provider.adapter_credentials)?,
            serde_json::json!({"apiKey": "fixture-secret"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&provider.vendor_options)?,
            serde_json::json!({
                "apiVersion": "2025-04-01-preview",
                "resourceName": "legacy-resource"
            })
        );
    }
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_update_keeps_the_selected_option_immutable() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .admin()
        .create_provider(catalog_provider_input(&gw, "immutable-provider-option").await?)
        .await?;

    let channel_error = gw
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                channel: Some("codex".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("an existing Provider cannot switch to another channel");
    assert!(
        channel_error
            .to_string()
            .contains("cannot be changed after creation")
    );

    let protocol_error = gw
        .admin()
        .update_provider(
            &provider.id,
            UpdateProvider {
                protocol: Some("google-gemini".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("a Catalog Provider cannot change its protocol");
    assert!(
        protocol_error
            .to_string()
            .contains("cannot be changed after creation")
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn copy_provider_uses_numbered_suffix_when_copy_name_exists() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let original = gw
        .admin()
        .create_provider(api_key_provider_input("source-provider"))
        .await?;
    gw.admin().copy_provider(&original.id).await?;

    let second_copy = gw.admin().copy_provider(&original.id).await?;

    assert_eq!(second_copy.name, "source-provider_Copy2");

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn copy_provider_can_copy_matching_route_targets_to_copied_provider() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let original = gw
        .admin()
        .create_provider(api_key_provider_input("route-source-provider"))
        .await?;
    let fallback = gw
        .admin()
        .create_provider(api_key_provider_input("route-fallback-provider"))
        .await?;
    add_manual_provider_model(&gw, &original.id, "source-upstream-model").await?;
    add_manual_provider_model(&gw, &fallback.id, "fallback-upstream-model").await?;

    let source_route = gw
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "source-model".to_string(),
            display_name: None,
            balance: Some("traffic_equalization".to_string()),
            targets: vec![
                CreateTarget {
                    provider_id: original.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "source-upstream-model".to_string(),
                    enabled: true,
                    priority: Some(100_000),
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
                    model: "fallback-upstream-model".to_string(),
                    enabled: true,
                    priority: Some(0),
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

    let copied = gw
        .admin()
        .copy_provider_with_options(
            &original.id,
            CopyProviderOptions {
                append_targets: true,
            },
        )
        .await?;

    assert!(!copied.is_enabled);
    let copied_provider_model = gw
        .admin()
        .get_provider_model(&copied.id, "source-upstream-model")
        .await?;
    assert!(copied_provider_model.available);
    let models = gw.admin().list_models().await?;
    assert_eq!(
        models.len(),
        1,
        "copying route targets must not create new routes"
    );
    assert!(
        models
            .iter()
            .all(|model| model.model_id != "source-model_Copy")
    );

    let updated_model = models
        .iter()
        .find(|model| model.id == source_route.id)
        .expect("source route should remain");
    assert_eq!(updated_model.model_id, "source-model");
    assert_eq!(updated_model.balance, "traffic_equalization");
    let primary = updated_model
        .primary_target()
        .expect("retained primary Target");
    assert_eq!(
        primary.provider_id().unwrap().as_str(),
        original.id.as_str()
    );
    assert_eq!(primary.model().unwrap().as_str(), "source-upstream-model");
    assert_eq!(updated_model.targets.len(), 3);
    assert!(updated_model.targets.iter().any(|target| {
        target
            .provider_id()
            .is_some_and(|id| id.as_str() == original.id.as_str())
            && target
                .model()
                .is_some_and(|m| m.as_str() == "source-upstream-model")
            && target.priority == 100_000
    }));
    assert!(updated_model.targets.iter().any(|target| {
        target
            .provider_id()
            .is_some_and(|id| id.as_str() == copied.id.as_str())
            && target
                .model()
                .is_some_and(|m| m.as_str() == "source-upstream-model")
            && target.priority == 100_000
    }));
    assert!(updated_model.targets.iter().any(|target| {
        target
            .provider_id()
            .is_some_and(|id| id.as_str() == fallback.id.as_str())
            && target
                .model()
                .is_some_and(|m| m.as_str() == "fallback-upstream-model")
            && target.priority == 0
    }));

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn copy_provider_does_not_append_targets_by_default() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let original = gw
        .admin()
        .create_provider(api_key_provider_input("no-route-copy-provider"))
        .await?;
    add_manual_provider_model(&gw, &original.id, "source-upstream-model").await?;

    gw.admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "no-route-copy-model".to_string(),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: original.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "source-upstream-model".to_string(),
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
        })
        .await?;

    gw.admin().copy_provider(&original.id).await?;

    let models = gw.admin().list_models().await?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].targets.len(), 1);
    assert_eq!(
        models[0].targets[0].provider_id().unwrap().as_str(),
        original.id.as_str()
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn copy_oauth_provider_copies_credential_binding() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let original = gw
        .storage
        .providers()
        .create(oauth_provider_record())
        .await?;
    seed_oauth_credential(&gw, &original.id, "copy-access-token", "copy-refresh-token").await?;

    let copied = gw.admin().copy_provider(&original.id).await?;
    let copied_credential = gw.storage.oauth_credentials().get(&copied.id).await?;

    assert_eq!(copied.name, format!("{}_Copy", original.name));
    assert_eq!(copied.auth_mode, "oauth");
    assert!(copied.api_key.is_empty());
    assert_eq!(
        copied_credential
            .as_ref()
            .map(|cred| cred.access_token.as_str()),
        Some("copy-access-token"),
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn logout_provider_oauth_preserves_oauth_mode_and_disconnects_binding() -> anyhow::Result<()>
{
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let provider = gw
        .storage
        .providers()
        .create(oauth_provider_record())
        .await?;
    seed_oauth_credential(&gw, &provider.id, "test-access-token", "test-refresh-token").await?;

    let status = gw.admin().logout_provider_oauth(&provider.id).await?;
    assert_eq!(status.status, "disconnected");

    let updated = gw.admin().get_provider(&provider.id).await?;
    assert_eq!(updated.effective_auth_mode(), "oauth");
    assert!(updated.api_key.is_empty());
    let oauth_cred = gw.storage.oauth_credentials().get(&provider.id).await?;
    assert!(
        oauth_cred.is_none(),
        "oauth credential should be deleted after logout"
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn catalog_provider_uses_runtime_discovery_without_expanding_scope() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        let body = r#"{"data":[{"id":"account-only-model"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        anyhow::Ok(())
    });

    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "catalog-openai-account".to_string(),
            vendor: Some("openai".to_string()),
            protocol: "open-responses".to_string(),
            base_url: format!("http://{address}"),
            preset_key: Some("openai".to_string()),
            channel: Some("default".to_string()),
            models_source: Some("catalog".to_string()),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"api_key":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let stored = gw.admin().get_provider(&provider.id).await?;
    assert_eq!(stored.preset_key.as_deref(), Some("openai"));
    assert_eq!(stored.channel.as_deref(), Some("default"));

    let summary = gw.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(summary.added, 1);
    let models = gw.admin().list_provider_models(&provider.id).await?;
    assert_eq!(models.models.len(), 1);
    assert_eq!(models.models[0].id, "account-only-model");
    timeout(Duration::from_secs(5), server).await???;
    let model = gw
        .admin()
        .get_provider_model(&provider.id, "account-only-model")
        .await?;
    assert!(model.metadata.description.is_none());
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn catalog_marker_on_a_live_channel_never_reaches_the_catalog() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        let body = r#"{"data":[{"id":"account-only-model"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        anyhow::Ok(())
    });

    // No seeded scope and no catalog remote: any catalog scope resolution
    // fails deterministically.
    let data_dir = tempfile::tempdir()?;
    let gw = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "legacy-catalog-openai".to_string(),
            vendor: Some("openai".to_string()),
            protocol: "open-responses".to_string(),
            base_url: format!("http://{address}"),
            preset_key: Some("openai".to_string()),
            channel: Some("default".to_string()),
            models_source: Some("catalog".to_string()),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"api_key":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    // Pure discovery (no canonical enrichment) must not touch the Provider
    // Catalog for a channel that does not declare catalog consumption.
    let models = gw.admin().test_provider_models(&provider.id).await?;
    assert_eq!(models, ["account-only-model"]);
    timeout(Duration::from_secs(5), server).await???;
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn catalog_marker_on_a_consuming_channel_still_propagates_catalog_failures()
-> anyhow::Result<()> {
    // No seeded scope and no catalog remote: resolving the scope fails, and
    // a consuming channel must propagate that failure.
    let data_dir = tempfile::tempdir()?;
    let gw = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "catalog-deepseek".to_string(),
            vendor: Some("deepseek".to_string()),
            protocol: "openai-compatible".to_string(),
            base_url: "https://api.deepseek.com/v1".to_string(),
            preset_key: Some("deepseek".to_string()),
            channel: Some("default".to_string()),
            models_source: Some("catalog".to_string()),
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: r#"{"api_key":"sk-test"}"#.to_string(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;

    let error = gw
        .admin()
        .test_provider_models(&provider.id)
        .await
        .expect_err("catalog-consuming discovery must propagate scope failures");
    assert!(
        format!("{error:#}").contains("scope refresh failed for deepseek"),
        "unexpected error: {error:#}"
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

async fn inventory_runtime_fixture() -> anyhow::Result<(
    tempfile::TempDir,
    Gateway,
    String,
    tokio::sync::mpsc::Receiver<tokio::net::TcpStream>,
    tokio::task::JoinHandle<()>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (requests, received) = tokio::sync::mpsc::channel(8);
    let upstream = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                if size == 0 {
                    return;
                }
                bytes.extend_from_slice(&buffer[..size]);
                if bytes.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    break;
                }
            }
            if requests.send(socket).await.is_err() {
                return;
            }
        }
    });
    let storage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
    let provider = storage
        .providers()
        .create(CreateProviderRecord {
            name: "scheduled-loopback".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: format!("http://{address}/v1"),
            preset_key: None,
            channel: Some("default".into()),
            models_source: Some(format!("http://{address}/v1/models")),
            static_models: None,
            api_key: "synthetic-key".into(),
            adapter_credentials: r#"{"apiKey":"synthetic-key"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    let data_dir = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        catalog_background_refresh: false,
        config_poll_interval: Duration::ZERO,
        ..Default::default()
    };
    let gw = Gateway::from_storage(config, storage).await?;
    Ok((data_dir, gw, provider.id, received, upstream))
}

async fn answer_inventory(socket: &mut tokio::net::TcpStream, model: &str) -> anyhow::Result<()> {
    let body = serde_json::json!({"data":[{"id":model}]}).to_string();
    socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    Ok(())
}

async fn confirmed_inventory_check(
    gw: &Gateway,
    id: &str,
) -> anyhow::Result<stravia_core::provider_models::ProviderModelSyncSummary> {
    // Keep the controlled runtime runnable while the real loopback plugin completes.
    // No timer is advanced and no private scheduler state is inspected.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        let state = gw.admin().provider_model_sync_state(id).await?;
        if !state.in_progress
            && let Some(summary) = state.last_check
        {
            return Ok(summary);
        }
        tokio::task::yield_now().await;
    }
    anyhow::bail!("loopback discovery did not publish a completed check")
}

#[tokio::test]
async fn inventory_runtime_startup_hourly_boundary_and_manual_join() -> anyhow::Result<()> {
    use stravia_core::provider_models::{
        ModelChangeQuery, ModelChangeSource, UpdateProviderModelSyncState,
    };
    tokio::time::pause();
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (data_dir, gw, id, mut requests, upstream) = inventory_runtime_fixture().await?;
    // 时钟暂停后显式驱动 Tokio 首个毫秒 timer tick，避免守卫阻止
    // 启动时立即到期的 interval 被 timer wheel 唤醒。
    tokio::time::advance(Duration::from_millis(1)).await;
    let mut startup = requests
        .recv()
        .await
        .expect("startup discovers saved connection");
    assert!(gw.admin().provider_model_sync_state(&id).await?.in_progress);
    let admin = gw.admin();
    let mut manual = Box::pin(admin.sync_provider_models(&id));
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(manual.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    answer_inventory(&mut startup, "runtime-first").await?;
    let joined = manual.await?;
    assert_eq!(joined.source, ModelChangeSource::AutomaticSync);
    assert_eq!(joined.added, 1);
    let state = gw.admin().provider_model_sync_state(&id).await?;
    assert_eq!(state.last_check.as_ref(), Some(&joined));
    let record = gw
        .admin()
        .get_model_change(
            joined
                .record_id
                .as_deref()
                .expect("startup records additions"),
        )
        .await?;
    assert!(record.initial_sync);
    assert_eq!(record.changes[0].model_id, "runtime-first");
    assert!(
        requests.try_recv().is_err(),
        "manual join must not send another Discover"
    );

    tokio::time::advance(Duration::from_secs(3599)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(
        requests.try_recv().is_err(),
        "no discovery before the one-hour boundary"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    let mut hourly = requests
        .recv()
        .await
        .expect("hourly discovery at the boundary");
    answer_inventory(&mut hourly, "runtime-second").await?;
    let hourly = confirmed_inventory_check(&gw, &id).await?;
    assert_eq!(hourly.source, ModelChangeSource::AutomaticSync);
    assert_eq!((hourly.added, hourly.missing), (1, 1));
    assert_ne!(hourly.record_id, joined.record_id);
    gw.admin()
        .update_provider_model_sync_state(
            &id,
            UpdateProviderModelSyncState {
                automatic_sync: false,
            },
        )
        .await?;
    tokio::time::advance(Duration::from_secs(3600)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(
        requests.try_recv().is_err(),
        "disabled preference skips scheduled discovery"
    );
    assert!(
        gw.admin()
            .provider_model_sync_state(&id)
            .await?
            .pause_reason
            .is_some()
    );
    let manual = gw.admin();
    let id_copy = id.clone();
    let manual = tokio::spawn(async move { manual.sync_provider_models(&id_copy).await });
    let mut request = requests
        .recv()
        .await
        .expect("disabled preference does not block manual discovery");
    answer_inventory(&mut request, "runtime-second").await?;
    let unchanged = manual.await??;
    assert_eq!(unchanged.source, ModelChangeSource::ManualSync);
    assert!(unchanged.record_id.is_none());
    let history = gw
        .admin()
        .list_model_changes(ModelChangeQuery {
            provider_id: Some(id),
            ..Default::default()
        })
        .await?;
    assert_eq!(history.records.len(), 2);
    gw.admin()
        .update_provider(
            history.records[0].provider_id.as_str(),
            UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    gw.admin()
        .update_provider_model_sync_state(
            history.records[0].provider_id.as_str(),
            UpdateProviderModelSyncState {
                automatic_sync: true,
            },
        )
        .await?;
    tokio::time::advance(Duration::from_secs(3600)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(
        requests.try_recv().is_err(),
        "disabled Provider skips automatic discovery even with enabled preference"
    );
    let disabled = gw
        .admin()
        .provider_model_sync_state(history.records[0].provider_id.as_str())
        .await?;
    assert_eq!(disabled.last_check.as_ref(), Some(&unchanged));
    assert_eq!(
        disabled.pause_reason.as_deref(),
        Some("Provider is disabled")
    );
    gw.shutdown().await;
    clock_guard.abort();
    upstream.abort();
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn inventory_runtime_shutdown_closes_discovery_network() -> anyhow::Result<()> {
    let (data_dir, gw, id, mut requests, upstream) = inventory_runtime_fixture().await?;
    let mut pending = requests
        .recv()
        .await
        .expect("startup reaches loopback upstream");
    assert!(gw.admin().provider_model_sync_state(&id).await?.in_progress);
    gw.request_shutdown();
    let mut buffer = [0_u8; 1];
    assert_eq!(
        timeout(Duration::from_secs(2), pending.read(&mut buffer)).await??,
        0,
        "shutdown request must close discovery before the HTTP host drains"
    );
    gw.shutdown().await;
    assert!(!gw.admin().provider_model_sync_state(&id).await?.in_progress);
    upstream.abort();
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn inventory_runtime_stale_edit_preserves_manual_specification() -> anyhow::Result<()> {
    use stravia_core::provider_models::{
        ModelChangeOutcome, ModelChangeQuery, ProviderModelSyncFailure,
    };
    let (data_dir, gw, id, mut requests, upstream) = inventory_runtime_fixture().await?;
    let mut startup = requests.recv().await.expect("startup discovery");
    answer_inventory(&mut startup, "runtime-edited").await?;
    confirmed_inventory_check(&gw, &id).await?;
    let detail = gw.admin().get_provider_model(&id, "runtime-edited").await?;
    let admin = gw.admin();
    let provider_id = id.clone();
    let sync = tokio::spawn(async move { admin.sync_provider_models(&provider_id).await });
    let mut request = requests
        .recv()
        .await
        .expect("manual discovery snapshots inventory");
    gw.admin()
        .update_provider_model(
            &id,
            "runtime-edited",
            UpdateProviderModel {
                changes: std::collections::BTreeMap::from([
                    (
                        "name".to_string(),
                        serde_json::json!("My owned specification"),
                    ),
                    ("limit.context".to_string(), serde_json::json!(4096)),
                    ("reasoning_efforts".to_string(), serde_json::json!(["low"])),
                ]),
                revision: detail.revision,
            },
        )
        .await?;
    answer_inventory(&mut request, "runtime-edited").await?;
    let error = sync
        .await?
        .expect_err("discovery must not commit over an intervening model edit");
    let failure = error
        .downcast_ref::<ProviderModelSyncFailure>()
        .expect("persisted typed failure");
    assert_eq!(failure.summary.outcome, ModelChangeOutcome::Failure);
    assert_eq!(failure.summary.added, 0);
    let record = gw
        .admin()
        .get_model_change(
            failure
                .summary
                .record_id
                .as_deref()
                .expect("failure has actual saved identity"),
        )
        .await?;
    assert_eq!(record.outcome, ModelChangeOutcome::Failure);
    assert!(record.changes.is_empty());
    let retained = gw.admin().get_provider_model(&id, "runtime-edited").await?;
    assert_eq!(
        retained.metadata.name.as_deref(),
        Some("My owned specification")
    );
    assert_eq!(
        retained
            .metadata
            .limit
            .as_ref()
            .and_then(|limit| limit.context),
        Some(4096)
    );
    assert!(matches!(
        retained.snapshot_state,
        SnapshotState::Imported { .. }
    ));
    let history = gw
        .admin()
        .list_model_changes(ModelChangeQuery {
            provider_id: Some(id),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        history.records.len(),
        2,
        "ordinary metadata edit creates no timeline entry and stale sync creates no success"
    );
    gw.shutdown().await;
    upstream.abort();
    drop(gw);
    data_dir.close()?;
    Ok(())
}

async fn build_gateway() -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let data_dir = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let mut gw = Gateway::from_storage(
        config,
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    gw.provider_catalog = gw
        .provider_catalog
        .with_source_override(Arc::new(TestCatalogSource));
    for provider_id in ["openai", "google", "minimax"] {
        seed_provider_scope(&gw.config.data_dir, provider_id, OPENAI_SCOPE)?;
    }
    Ok((data_dir, gw))
}

async fn add_manual_provider_model(
    gw: &Gateway,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<()> {
    gw.admin()
        .create_manual_provider_model(
            provider_id,
            model_id,
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": model_id,
                    "name": model_id,
                    "modalities": {"input": ["text"], "output": ["text"]},
                }),
                template_id: None,
            },
        )
        .await?;
    Ok(())
}

// ── config epoch tests ─────────────────────────────────────────────────────

#[tokio::test]
async fn config_epoch_starts_at_zero_and_increments_on_model_create() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;

    let epoch_before: i64 = gw
        .storage
        .settings()
        .get("config_epoch")
        .await?
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let provider = gw
        .admin()
        .create_provider(api_key_provider_input("epoch-test-provider"))
        .await?;
    add_manual_provider_model(&gw, &provider.id, "gpt-4").await?;
    gw.admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "epoch-test-model".to_string(),
            display_name: None,
            balance: Some("traffic_equalization".to_string()),
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-4".to_string(),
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
        })
        .await?;

    let epoch_after: i64 = gw
        .storage
        .settings()
        .get("config_epoch")
        .await?
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    assert!(
        epoch_after > epoch_before,
        "config_epoch should increment after create_model: before={epoch_before} after={epoch_after}"
    );
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn config_epoch_increments_on_model_update_and_delete() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider = gw
        .admin()
        .create_provider(api_key_provider_input("epoch-update-provider"))
        .await?;
    add_manual_provider_model(&gw, &provider.id, "gpt-4").await?;
    let model = gw
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "epoch-update-model".to_string(),
            display_name: None,
            balance: Some("traffic_equalization".to_string()),
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-4".to_string(),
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
        })
        .await?;

    let epoch_before_update: i64 = gw
        .storage
        .settings()
        .get("config_epoch")
        .await?
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    gw.admin()
        .update_model(
            &model.model_id,
            UpdateRoute {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;

    let epoch_after_update: i64 = gw
        .storage
        .settings()
        .get("config_epoch")
        .await?
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(
        epoch_after_update > epoch_before_update,
        "epoch should increment on update"
    );

    gw.admin().delete_model(&model.model_id).await?;

    let epoch_after_delete: i64 = gw
        .storage
        .settings()
        .get("config_epoch")
        .await?
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(
        epoch_after_delete > epoch_after_update,
        "epoch should increment on delete"
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

// ── readyz (StorageBootstrap::health) ─────────────────────────────────────

#[tokio::test]
async fn schema_compatible_is_false_when_migrations_skipped() -> anyhow::Result<()> {
    // Create a SQLite pool on a fresh directory without running any migrations.
    // Gateway::new() would fail at RouteCache load, so test directly at storage level.
    let dir = tempfile::tempdir()?;
    let pool = stravia_core::db::init_pool(dir.path()).await?;
    let storage = stravia_core::storage::SqliteStorage::from_pool(pool.clone());

    let health = storage.bootstrap().health().await?;

    assert!(
        health.can_connect,
        "should still connect to SQLite even without schema"
    );
    assert!(
        !health.schema_compatible,
        "schema_compatible must be false when models table has not been created"
    );
    drop(storage);
    pool.close().await;
    dir.close()?;
    Ok(())
}

fn oauth_provider_record() -> CreateProviderRecord {
    CreateProviderRecord {
        name: format!("oauth-provider-{}", Uuid::new_v4()),
        vendor: Some("openai-codex".to_string()),
        protocol: "open-responses".to_string(),
        base_url: CODEX_RUNTIME_URL.to_string(),
        preset_key: Some("openai".to_string()),
        channel: Some("codex".to_string()),
        models_source: Some("catalog".to_string()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".to_string(),
        vendor_options: "{}".into(),
        auth_mode: "oauth".to_string(),
        proxy_mode: "none".to_string(),
    }
}

fn api_key_provider_input(name: &str) -> CreateProvider {
    CreateProvider {
        name: Some(name.to_string()),
        source: ProviderSourceInput::Custom {
            vendor: "openai".to_string(),
            channel: "default".to_string(),
            protocol: Some("openai-compatible".to_string()),
            base_url: "https://api.openai.com/v1".to_string(),
            models_source: Some("https://api.openai.com/v1/models".to_string()),
            static_models: Some("gpt-test\ntext-test".to_string()),
        },
        credential: ProviderCredentialInput::ApiKey {
            value: "sk-test".to_string(),
        },
        vendor_options: Default::default(),
        proxy_mode: "system".to_string(),
    }
}

async fn catalog_provider_input(gw: &Gateway, name: &str) -> anyhow::Result<CreateProvider> {
    catalog_provider_input_for(gw, name, "openai").await
}

async fn catalog_provider_input_for(
    gw: &Gateway,
    name: &str,
    provider_id: &str,
) -> anyhow::Result<CreateProvider> {
    let catalog = gw.admin().catalog_choices().await;
    let provider = catalog
        .providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("{provider_id} missing from built-in Catalog"))?;
    let channel = provider
        .channels
        .iter()
        .find(|channel| channel.id == "default")
        .ok_or_else(|| anyhow::anyhow!("{provider_id} default channel missing"))?;
    Ok(CreateProvider {
        name: Some(name.to_string()),
        source: ProviderSourceInput::Catalog {
            provider_id: provider.id.clone(),
            channel_id: channel.id.clone(),
            fingerprint: channel.fingerprint.clone(),
            base_url_override: None,
        },
        credential: ProviderCredentialInput::ApiKey {
            value: "sk-test".to_string(),
        },
        vendor_options: Default::default(),
        proxy_mode: "none".to_string(),
    })
}

async fn seed_oauth_credential(
    gw: &Gateway,
    provider_id: &str,
    access_token: &str,
    refresh_token: &str,
) -> anyhow::Result<()> {
    gw.storage
        .oauth_credentials()
        .upsert(
            provider_id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".to_string(),
                scheme: "oauth_auth_code_pkce".to_string(),
                access_token: access_token.to_string(),
                refresh_token: Some(refresh_token.to_string()),
                expires_at: Some(FAR_FUTURE_RFC3339.to_string()),
                resource_url: Some(CODEX_RUNTIME_URL.to_string()),
                subject_id: Some("acct_test".to_string()),
                scopes: Some("[\"openid\",\"offline_access\"]".to_string()),
                meta: Some(format!(r#"{{"access_token":"{access_token}"}}"#)),
            },
        )
        .await?;
    Ok(())
}

// ── provider_icon: embedded SVG / catalog logo / website favicon ────────────

const ICON_TEST_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"></svg>"#;
const ICON_TEST_PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn seed_catalog_logo(
    data_dir: &std::path::Path,
    provider_id: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let path = stravia_core::data_paths::DataPaths::new(data_dir)
        .catalog_root()
        .join("catalog/logos")
        .join(format!("{provider_id}.svg"));
    std::fs::create_dir_all(path.parent().expect("logo path has a parent"))?;
    std::fs::write(path, body)?;
    Ok(())
}

fn seed_catalog_favicon(
    data_dir: &std::path::Path,
    origin_file_key: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let path = stravia_core::data_paths::DataPaths::new(data_dir)
        .catalog_root()
        .join("catalog/favicons")
        .join(origin_file_key);
    std::fs::create_dir_all(path.parent().expect("favicon path has a parent"))?;
    std::fs::write(path, body)?;
    Ok(())
}

async fn saved_icon_provider(
    gw: &Gateway,
    vendor: &str,
    base_url: &str,
) -> anyhow::Result<Provider> {
    let provider = gw
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Saved icon provider".to_string(),
            vendor: Some(vendor.to_string()),
            protocol: "openai-compatible".to_string(),
            base_url: base_url.to_string(),
            preset_key: Some(vendor.to_string()),
            channel: Some("default".to_string()),
            models_source: None,
            static_models: None,
            api_key: "sk-test".to_string(),
            adapter_credentials: "{}".to_string(),
            vendor_options: "{}".to_string(),
            auth_mode: "apikey".to_string(),
            proxy_mode: "none".to_string(),
        })
        .await?;
    Ok(provider)
}

#[tokio::test]
async fn provider_icon_serves_the_catalog_logo_for_a_descriptor_identity() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    seed_catalog_logo(&gw.config.data_dir, "alibaba-token-plan-cn", ICON_TEST_SVG)?;

    let icon = gw.provider_icon("alibaba-token-plan-cn").await?;

    assert_eq!(icon.content_type, "image/svg+xml");
    assert_eq!(icon.body, ICON_TEST_SVG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_resolves_a_saved_connection_to_its_catalog_logo() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider =
        saved_icon_provider(&gw, "alibaba-token-plan-cn", "https://icon-test.invalid/v1").await?;
    seed_catalog_logo(&gw.config.data_dir, "alibaba-token-plan-cn", ICON_TEST_SVG)?;

    let icon = gw.provider_icon(&provider.id).await?;

    assert_eq!(icon.content_type, "image/svg+xml");
    assert_eq!(icon.body, ICON_TEST_SVG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_falls_back_to_the_connection_origin_favicon() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider = saved_icon_provider(&gw, "custom", "https://icon-test.invalid/v1").await?;
    // `https://icon-test.invalid` sanitizes to this cache file name; the logo
    // fetch is unscripted and fails, so only the favicon cache can serve.
    seed_catalog_favicon(
        &gw.config.data_dir,
        "https---icon-test.invalid",
        ICON_TEST_PNG,
    )?;

    let icon = gw.provider_icon(&provider.id).await?;

    assert_eq!(icon.content_type, "image/png");
    assert_eq!(icon.body, ICON_TEST_PNG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_prefers_the_catalog_logo_over_a_website_favicon() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    let provider = saved_icon_provider(&gw, "custom", "https://icon-test.invalid/v1").await?;
    seed_catalog_logo(&gw.config.data_dir, "custom", ICON_TEST_SVG)?;
    seed_catalog_favicon(
        &gw.config.data_dir,
        "https---icon-test.invalid",
        ICON_TEST_PNG,
    )?;

    let icon = gw.provider_icon(&provider.id).await?;

    assert_eq!(icon.content_type, "image/svg+xml");
    assert_eq!(icon.body, ICON_TEST_SVG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_prefers_embedded_svg_for_provider_and_catalog_identities()
-> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let descriptor = gw.admin().vendor_metadata("openai-codex")?;
    let svg = descriptor
        .icon_svg
        .as_deref()
        .expect("Codex embeds its brand SVG");
    let catalog_id = descriptor
        .catalog_id
        .as_deref()
        .expect("Codex declares a catalog identity");
    let catalog_descriptor = gw.admin().vendor_metadata(catalog_id)?;
    assert!(catalog_descriptor.icon_svg.is_none());
    assert_ne!(descriptor.provider_id, catalog_id);
    seed_catalog_logo(&gw.config.data_dir, &descriptor.provider_id, ICON_TEST_SVG)?;
    seed_catalog_logo(&gw.config.data_dir, catalog_id, ICON_TEST_SVG)?;

    // Exact provider identity wins over a different profile sharing its catalog id.
    for (key, expected) in [
        (descriptor.provider_id.as_str(), svg.as_bytes()),
        (catalog_id, ICON_TEST_SVG),
    ] {
        let icon = gw.provider_icon(key).await?;
        assert_eq!(icon.content_type, "image/svg+xml");
        assert_eq!(icon.body, expected);
    }
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_prefers_embedded_svg_for_a_saved_connection() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let descriptor = gw.admin().vendor_metadata("openai-codex")?;
    let svg = descriptor
        .icon_svg
        .as_deref()
        .expect("Codex embeds its brand SVG");
    let provider = saved_icon_provider(&gw, "openai-codex", "https://icon-test.invalid/v1").await?;
    seed_catalog_logo(&gw.config.data_dir, "openai", ICON_TEST_SVG)?;
    seed_catalog_favicon(
        &gw.config.data_dir,
        "https---icon-test.invalid",
        ICON_TEST_PNG,
    )?;

    let icon = gw.provider_icon(&provider.id).await?;
    assert_eq!(icon.content_type, "image/svg+xml");
    assert_eq!(icon.body, svg.as_bytes());
    assert_ne!(icon.body, ICON_TEST_SVG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_errors_when_no_source_matches() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;

    assert!(gw.provider_icon("ghost-provider").await.is_err());
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_serves_base_provider_icon() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;

    let icon = gw.provider_icon("base").await?;
    assert_eq!(icon.content_type, "image/svg+xml");
    let svg = String::from_utf8(icon.body)?;
    assert!(svg.contains("<svg"), "base icon must contain svg root");

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn vendor_plugins_summary_includes_registered_icon_svg() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;

    let plugins = gw.admin().list_vendor_plugins().await?;
    let base = plugins
        .iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("base plugin exists");
    let base_svg = base.icon_svg.as_deref().expect("base plugin has icon_svg");
    assert!(base_svg.contains("<svg"), "base icon must be SVG");

    let codex = plugins
        .iter()
        .find(|plugin| plugin.vendor_id == "openai-codex")
        .expect("openai-codex plugin exists");
    let codex_svg = codex
        .icon_svg
        .as_deref()
        .expect("codex plugin has registered icon_svg");
    assert!(codex_svg.contains("<svg"), "codex icon must be SVG");

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}
