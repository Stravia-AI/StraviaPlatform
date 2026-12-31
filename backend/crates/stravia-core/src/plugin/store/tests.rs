use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use rust_decimal::Decimal;
use serde_json::json;

use crate::provider_models::{
    ModelCost, ModelLimit, PriceComponents, ProviderModelCostRule, ProviderModelCostRuleKind,
    ProviderModelMetadata, ProviderModelPresence, ProviderModelRecord,
    ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState, SourceStamp,
};

use super::packages::reset_memory_model;
use super::{DataReset, InstalledPlugin, ProviderReset, has_plugin_model_metadata};

#[tokio::test]
async fn plugin_transaction_invalidates_runtime_configuration() -> anyhow::Result<()> {
    use crate::db::models::CreateProviderRecord;
    use crate::provider_models::NewProviderModelRecord;
    use crate::storage::{DynStorage, SqliteStorage};

    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let source: DynStorage = Arc::new(SqliteStorage::from_pool(pool));
    let config = crate::runtime_config::RuntimeConfig::attach(source).await?;
    let provider = config
        .providers()
        .create(CreateProviderRecord {
            name: "runtime provider".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "http://127.0.0.1:9".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "local-test-credential".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{\"old\":true}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let mut metadata = ProviderModelMetadata::bare("model");
    metadata
        .extensions
        .insert("plugin-field".into(), json!(true));
    config
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id: "model".into(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata,
            },
            None,
        )
        .await?;
    assert_eq!(
        config.providers().get(&provider.id).await?.unwrap().api_key,
        "local-test-credential"
    );
    assert_eq!(
        config
            .provider_models()
            .find(&provider.id, "MODEL")
            .await?
            .unwrap()
            .presence,
        ProviderModelPresence::Present
    );
    config
        .vendor_plugins()
        .install(
            &InstalledPlugin {
                vendor_id: "custom".into(),
                version: "test".into(),
                source: "local".into(),
                descriptor: "{}".into(),
                component: Bytes::new(),
                digest: "test".into(),
                revision: 1,
                data_epoch: 1,
                installed_at: 1,
                origin: None,
            },
            None,
            &[ProviderReset {
                impact: DataReset {
                    provider_id: provider.id.clone(),
                    options: true,
                    credentials: true,
                    models: true,
                    private_state: false,
                },
                expected_vendor: "custom".into(),
                retained_adapter_credentials: "{}".into(),
                retained_options: "{}".into(),
            }],
        )
        .await?;
    let current = config.providers().get(&provider.id).await?.unwrap();
    assert!(current.api_key.is_empty());
    assert_eq!(current.vendor_options, "{}");
    let model = config
        .provider_models()
        .find(&provider.id, "model")
        .await?
        .unwrap();
    assert_eq!(model.presence, ProviderModelPresence::Missing);
    assert!(!model.metadata.extensions.contains_key("plugin-field"));
    Ok(())
}

fn model(source_kind: ProviderModelSourceKind) -> ProviderModelRecord {
    let metadata = ProviderModelMetadata {
        id: Some("model-a".to_owned()),
        name: Some("人工名称".to_owned()),
        description: Some("人工描述".to_owned()),
        family: Some("family-a".to_owned()),
        reasoning_efforts: Some(vec!["low".to_owned(), "high".to_owned()]),
        limit: Some(ModelLimit {
            output: None,
            context: Some(128_000),
        }),
        cost: Some(ModelCost {
            prices: PriceComponents {
                input: Some(Decimal::new(125, 2)),
                output: Some(Decimal::new(250, 2)),
                ..PriceComponents::default()
            },
            ..ModelCost::default()
        }),
        status: Some("deprecated".to_owned()),
        experimental: Some(json!({"vendor_flag": true})),
        provider: Some(json!({"upstream": "model-a"})),
        extensions: BTreeMap::from([("opaque".to_owned(), json!({"rank": 7}))]),
        ..ProviderModelMetadata::default()
    };
    ProviderModelRecord {
        provider_id: "provider-a".to_owned(),
        model_id: "model-a".to_owned(),
        source_kind,
        snapshot_state: SnapshotState::Imported {
            source: SourceStamp::ProviderCatalog {
                provider_id: "catalog-a".to_owned(),
            },
            pinned: BTreeSet::new(),
        },
        source_metadata: None,
        metadata_source_provider_id: Some("catalog-a".to_owned()),
        presence: ProviderModelPresence::Present,
        selection_policy: ProviderModelSelectionPolicy::ForceEnabled,
        metadata,
        revision: 4,
        created_at: "created".to_owned(),
        updated_at: "updated".to_owned(),
        cost_rules: vec![ProviderModelCostRule {
            rule_index: 0,
            kind: ProviderModelCostRuleKind::Tier,
            threshold_tokens: 128_000,
            prices: PriceComponents::default(),
        }],
    }
}

#[test]
fn plugin_model_metadata_detection_covers_each_owned_field() {
    let canonical = ProviderModelMetadata {
        id: Some("model-a".to_owned()),
        name: Some("人工名称".to_owned()),
        cost: Some(ModelCost::default()),
        ..ProviderModelMetadata::default()
    };
    assert!(!has_plugin_model_metadata(&canonical));

    for metadata in [
        ProviderModelMetadata {
            extensions: BTreeMap::from([("opaque".to_owned(), json!(true))]),
            ..canonical.clone()
        },
        ProviderModelMetadata {
            provider: Some(json!({})),
            ..canonical.clone()
        },
        ProviderModelMetadata {
            experimental: Some(json!({})),
            ..canonical.clone()
        },
        ProviderModelMetadata {
            status: Some("deprecated".to_owned()),
            ..canonical.clone()
        },
    ] {
        assert!(has_plugin_model_metadata(&metadata));
    }
}

#[test]
fn plugin_model_reset_preserves_core_owned_discovered_fields() {
    let mut actual = model(ProviderModelSourceKind::Discovered);
    let mut expected = actual.clone();
    expected.metadata.status = None;
    expected.metadata.experimental = None;
    expected.metadata.provider = None;
    expected.metadata.extensions.clear();
    expected.presence = ProviderModelPresence::Missing;
    expected.revision += 1;

    assert!(reset_memory_model(&mut actual));
    assert_eq!(actual, expected);
}

#[test]
fn plugin_model_reset_preserves_manual_presence_and_skips_canonical_only_records() {
    let mut manual = model(ProviderModelSourceKind::Manual);
    let mut expected_manual = manual.clone();
    expected_manual.metadata.status = None;
    expected_manual.metadata.experimental = None;
    expected_manual.metadata.provider = None;
    expected_manual.metadata.extensions.clear();
    expected_manual.revision += 1;

    assert!(reset_memory_model(&mut manual));
    assert_eq!(manual, expected_manual);

    let mut canonical_only = expected_manual;
    let unchanged = canonical_only.clone();
    assert!(!has_plugin_model_metadata(&canonical_only.metadata));
    assert!(!reset_memory_model(&mut canonical_only));
    assert_eq!(canonical_only, unchanged);
}
