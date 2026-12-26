use super::*;
use crate::{
    db::models::{CreateProviderRecord, UpdateProvider},
    storage::SqliteStorage,
};

pub(super) async fn source() -> anyhow::Result<(tempfile::TempDir, sqlx::SqlitePool, DynStorage)> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let source: DynStorage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    Ok((directory, pool, source))
}

fn provider() -> CreateProviderRecord {
    CreateProviderRecord {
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
        proxy_mode: "none".into(),
    }
}

#[tokio::test]
async fn fingerprint_storage_revision_latest_and_cascade() -> anyhow::Result<()> {
    use crate::storage::MemoryStorage;
    crate::test_support::enable_shared_test_cache();
    let (_directory, _pool, sqlite) = source().await?;
    let memory: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    for storage in [memory, sqlite] {
        fingerprint_storage_contract(storage, None).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn fingerprint_postgres_storage() -> anyhow::Result<()> {
    let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
    let redis = std::env::var("STRAVIA_TEST_REDIS_URL")?;
    let schema =
        crate::test_support::IsolatedPostgresSchema::connect_latest(&url, "fingerprint", 5).await?;
    let pg = Arc::new(crate::storage::PostgresStorage::from_pool(
        schema.pool.clone(),
    ));
    let result = fingerprint_storage_contract(pg, Some(redis)).await;
    schema.close().await?;
    result
}

async fn fingerprint_storage_contract(
    storage: DynStorage,
    redis_url: Option<String>,
) -> anyhow::Result<()> {
    use crate::{
        Gateway,
        config::GatewayConfig,
        fingerprint::*,
        provider_models::{
            NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
            ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
        },
    };
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            cache: crate::config::GatewayCacheConfig {
                redis_url,
                ..Default::default()
            },
            data_dir: dir.path().to_owned(),
            ..Default::default()
        },
        storage,
    )
    .await?;
    let config = gateway.storage();
    let p = config.providers().create(provider()).await?.id;
    let m = "team/test";
    let model = config
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: p.clone(),
                model_id: m.into(),
                source_kind: ProviderModelSourceKind::Manual,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata {
                    modalities: Some(crate::provider_models::ModelModalities::text_only()),
                    ..ProviderModelMetadata::bare(m)
                },
            },
            None,
        )
        .await?;
    let crate::provider_models::ProviderModelMutation::Applied(model) = model else {
        anyhow::bail!("model not created")
    };
    let store = config.fingerprints();
    let mut first = crate::fingerprint::fresh(&p, m);
    first.last_run_id = Some("before-edit".into());
    store.save_result(first).await?;
    assert_eq!(store.get(&p, m).await?.unwrap().revision, 0);
    let input = FingerprintTargetUpdate {
        model_id: m.into(),
        target_mode: FingerprintTargetMode::Auto,
        manual_target_id: None,
        top_k: 2,
        min_confidence: 0.5,
        reasoning_effort: FingerprintEffort::Low,
        revision: Some(0),
    };
    assert_eq!(
        gateway
            .update_fingerprint_target(&p, input.clone())
            .await?
            .revision,
        1
    );
    assert!(matches!(
        gateway.update_fingerprint_target(&p, input).await,
        Err(FingerprintProbeError::RevisionConflict)
    ));
    let mut row = store.get(&p, m).await?.unwrap();
    assert_eq!(row.last_run_id.as_deref(), Some("before-edit"));
    let mut in_flight = row.clone();
    assert_eq!(row.top_k, 2);
    row.top_k = 3;
    let stale = row.clone();
    assert_eq!(store.save(row).await?.unwrap().revision, 2);
    assert!(store.save(stale).await?.is_none());
    assert_eq!(store.list(&p).await?.len(), 1);
    in_flight.last_run_id = Some("after-edit".into());
    store.save_result(in_flight).await?;
    let editing = store.get(&p, m).await?.unwrap();
    assert_eq!((editing.top_k, editing.revision), (3, 2));
    assert_eq!(editing.last_run_id.as_deref(), Some("after-edit"));
    let result = gateway
        .run_model_fingerprint_probe(FingerprintProbeRequest {
            provider_id: p.clone(),
            model_id: m.into(),
            target_override: None,
            top_k: 3,
            min_confidence: 0.5,
            effort: FingerprintEffort::Low,
            persist_latest: true,
        })
        .await?;
    assert_eq!(result.outcome, FingerprintRunOutcome::Inconclusive);
    assert_eq!(
        result.inconclusive_reason,
        Some(FingerprintInconclusiveReason::BankUnavailable)
    );
    assert_eq!(
        gateway
            .fingerprint_detail(&p, m)
            .await?
            .status
            .last_run_id
            .as_ref(),
        Some(&result.run_id)
    );
    assert_eq!(
        config.provider_models().get(&p, m).await?.unwrap().revision,
        model.revision
    );
    let saved = store
        .save(editing)
        .await?
        .expect("probe must not invalidate edits");
    assert_eq!(saved.last_run_id.as_ref(), Some(&result.run_id));
    assert!(config.provider_models().delete_manual(&p, m).await?);
    assert!(store.get(&p, m).await?.is_none());
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn model_allowance_suspension_survives_restart_and_invalidates_snapshots()
-> anyhow::Result<()> {
    use crate::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    let (directory, pool, source) = source().await?;
    let config = RuntimeConfig::attach(source.clone()).await?;
    let provider = config.providers().create(provider()).await?;
    config
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id: "model/a".into(),
                source_kind: ProviderModelSourceKind::Manual,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata: ProviderModelMetadata::bare("model/a"),
            },
            None,
        )
        .await?;
    assert!(
        config
            .providers()
            .model_allowance_suspensions()
            .await?
            .is_empty()
    );
    let until_ms = chrono::Utc::now().timestamp_millis() + 86_400_000;
    config
        .providers()
        .record_model_allowance_suspension(&provider.id, "model/a", 20, until_ms)
        .await?;
    let snapshot = config.providers().model_allowance_suspensions().await?;
    assert_eq!(snapshot[&provider.id]["model/a"], until_ms);
    assert!(Arc::ptr_eq(
        &snapshot,
        &config.providers().model_allowance_suspensions().await?
    ));
    // Cached deadlines stay absolute: consumers can reject expiry without a write or reload.
    assert!(
        !snapshot[&provider.id]
            .values()
            .any(|deadline| *deadline > until_ms)
    );
    assert!(
        config
            .provider_models()
            .available_model_ids_by_provider()
            .await?[&provider.id]
            .contains("model/a")
    );
    drop(config);
    drop(source);
    pool.close().await;
    let reopened_pool = crate::db::init_pool(directory.path()).await?;
    let reopened: DynStorage = Arc::new(SqliteStorage::from_pool(reopened_pool.clone()));
    let config = RuntimeConfig::attach(reopened).await?;
    assert_eq!(
        config.providers().model_allowance_suspensions().await?[&provider.id]["model/a"],
        until_ms
    );
    config
        .providers()
        .clear_model_allowance_suspensions(&provider.id, None, 19)
        .await?;
    assert_eq!(
        config.providers().model_allowance_suspensions().await?[&provider.id]["model/a"],
        until_ms
    );
    config
        .providers()
        .clear_model_allowance_suspensions(&provider.id, Some("model/a"), 20)
        .await?;
    assert!(
        config
            .providers()
            .model_allowance_suspensions()
            .await?
            .is_empty()
    );
    config
        .providers()
        .record_model_allowance_suspension(&provider.id, "model/a", 30, until_ms)
        .await?;
    assert!(
        config
            .provider_models()
            .delete_manual(&provider.id, "model/a")
            .await?
    );
    assert!(
        config
            .providers()
            .model_allowance_suspensions()
            .await?
            .is_empty()
    );
    assert!(
        !config
            .provider_models()
            .available_model_ids_by_provider()
            .await?
            .contains_key(&provider.id)
    );
    drop(config);
    reopened_pool.close().await;
    Ok(())
}

#[tokio::test]
async fn copy_provider_misses_do_not_hide_later_results() -> anyhow::Result<()> {
    let (_directory, _pool, source) = source().await?;
    let config = RuntimeConfig::attach(source.clone()).await?;
    for n in 0..3 {
        let mut input = provider();
        input.name = format!("Copy {n}");
        let id = stravia_runtime_contract::identifier::ProviderId::new().into_string();
        assert!(config.providers().get(&id).await?.is_none());
        assert!(config.provider_models().find(&id, "short").await?.is_none());
        let model = crate::provider_models::NewProviderModelRecord {
            provider_id: id.clone(),
            model_id: "b/short".into(),
            source_kind: crate::provider_models::ProviderModelSourceKind::Manual,
            snapshot_state: crate::provider_models::SnapshotState::Local,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: crate::provider_models::ProviderModelPresence::Present,
            selection_policy: crate::provider_models::ProviderModelSelectionPolicy::Auto,
            metadata: crate::provider_models::ProviderModelMetadata::bare("b/short"),
        };
        source
            .routes()
            .put_batch(
                vec![],
                BindingChanges {
                    models: vec![model],
                    connection: Some((input.into_provider(id.clone()), None)),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(config.providers().get(&id).await?.unwrap().id, id);
        assert_eq!(
            config
                .provider_models()
                .find(&id, "short")
                .await?
                .unwrap()
                .model_id,
            "b/short"
        );
        assert!(
            config
                .provider_models()
                .find(&id, "a/short")
                .await?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn provider_changes_and_restart_keep_committed_configuration() -> anyhow::Result<()> {
    let (_directory, _pool, source) = source().await?;
    let config = RuntimeConfig::attach(source.clone()).await?;
    let provider = config.providers().create(provider()).await?;
    assert!(
        config
            .providers()
            .get(&provider.id)
            .await?
            .unwrap()
            .is_enabled
    );
    config
        .providers()
        .update(
            &provider.id,
            UpdateProvider {
                base_url: Some("http://127.0.0.1:19".into()),
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    let current = config.providers().get(&provider.id).await?.unwrap();
    assert!(!current.is_enabled);
    assert_eq!(current.base_url, "http://127.0.0.1:19");
    let restarted = RuntimeConfig::attach(source.clone()).await?;
    assert!(
        !restarted
            .providers()
            .get(&provider.id)
            .await?
            .unwrap()
            .is_enabled
    );
    config.providers().delete(&provider.id).await?;
    assert!(config.providers().get(&provider.id).await?.is_none());
    assert!(
        RuntimeConfig::attach(source)
            .await?
            .providers()
            .get(&provider.id)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn failed_setting_write_preserves_durable_value_and_propagates_error() -> anyhow::Result<()> {
    let (_directory, pool, source) = source().await?;
    let config = RuntimeConfig::attach(source).await?;
    let key = crate::outbound_proxy::SETTINGS_KEY;
    config.settings().set(key, "original").await?;
    assert_eq!(
        config.settings().get(key).await?.as_deref(),
        Some("original")
    );
    let mut connection = pool.begin_write().await?;
    sqlx::query("CREATE TRIGGER reject_proxy BEFORE UPDATE ON settings WHEN NEW.name = 'outbound_proxy' BEGIN SELECT RAISE(ABORT, 'test rejection'); END").execute(&mut *connection).await?;
    connection.commit().await?;
    assert!(config.settings().set(key, "rejected").await.is_err());
    assert_eq!(
        config.settings().get(key).await?.as_deref(),
        Some("original")
    );
    Ok(())
}

#[tokio::test]
async fn conditional_credential_and_allowance_changes_preserve_storage_contract()
-> anyhow::Result<()> {
    let (_directory, _pool, source) = source().await?;
    let config = RuntimeConfig::attach(source).await?;
    let provider = config.providers().create(provider()).await?;
    crate::storage::traits::verify_allowance_storage_contract(
        config.providers(),
        config.oauth_credentials(),
        provider,
    )
    .await
}

/// Creates a durable route for project model-visibility tests.
pub(super) async fn auth_route(config: &DynStorage) -> anyhow::Result<String> {
    use crate::db::models::{CreateTarget, PutRoute, RoutePurpose};

    let target_provider = config.providers().create(provider()).await?;
    let route = config
        .routes()
        .put(PutRoute {
            id: None,
            model_id: "route-a".into(),
            display_name: Some("Route A".into()),
            purpose: Some(RoutePurpose::Inference),
            is_enabled: true,
            selection_strategy: "traffic_equalization".into(),
            targets: Some(vec![CreateTarget {
                provider_id: target_provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-4o-mini".into(),
                enabled: true,
                priority: Some(1),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }]),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    Ok(route.id.to_string())
}

#[tokio::test]
async fn api_key_auth_projection_caches_reads_and_invalidates_immediately() -> anyhow::Result<()> {
    use crate::db::models::{CreateApiKey, CreateProject, UpdateApiKey};

    let (_directory, _pool, source) = source().await?;
    let config = RuntimeConfig::attach(source).await?;
    let route_id = auth_route(&config).await?;
    let project = config
        .projects()
        .expect("projects")
        .create(CreateProject {
            name: "restricted project".into(),
            allow_all_models: Some(false),
            model_ids: vec![route_id.clone()],
            spend_limit: Some("20.00".into()),
            ..Default::default()
        })
        .await?;

    let api_keys = config.api_keys().expect("api keys");
    let auth = config.auth().expect("auth");
    let created = api_keys
        .create(
            None,
            CreateApiKey {
                project_id: Some(project.id.clone()),
                name: "hot-key".into(),
                key: Some("sk-hot-secret-1".into()),
                rpm_limit: Some(60),
                spend_limit: Some("10.00".into()),
                ..Default::default()
            },
        )
        .await?;

    // Warm caches by token, id, and bound models.
    let found = auth
        .find_api_key("sk-hot-secret-1")
        .await?
        .expect("key found by token");
    assert_eq!(found.id, created.id);
    assert!(found.is_enabled);
    assert_eq!(
        auth.find_api_key_by_id(&created.id)
            .await?
            .expect("key found by id")
            .name,
        "hot-key"
    );
    assert!(auth.model_access_allowed(&created.id, &route_id).await?);
    assert!(
        !auth
            .model_access_allowed(&created.id, "other-route")
            .await?
    );
    assert_eq!(
        auth.list_bound_model_ids(&created.id).await?,
        vec![route_id.clone()]
    );

    // Random unknown tokens must not pollute or grow the positive cache.
    for i in 0..32 {
        assert!(
            auth.find_api_key(&format!("sk-invalid-{i}"))
                .await?
                .is_none()
        );
    }

    // Disabling and rotating key must invalidate immediately (0ms staleness).
    api_keys
        .update(
            &created.id,
            UpdateApiKey {
                key: Some("sk-hot-secret-2".into()),
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert!(auth.find_api_key("sk-hot-secret-1").await?.is_none());
    let rotated = auth
        .find_api_key("sk-hot-secret-2")
        .await?
        .expect("rotated key found");
    assert!(!rotated.is_enabled);

    // Custom currency setup converts spend_limit_nanos in DB and must invalidate cached records.
    let original_limit = rotated.spend_limit_nanos.expect("spend limit");
    let original_project_limit = auth
        .find_project_by_id(&project.id)
        .await?
        .expect("project before currency conversion")
        .spend_limit_nanos;
    config
        .money()
        .save_custom_currency("CNY", rust_decimal::Decimal::new(72, 1), None)
        .await?;
    let converted = auth
        .find_api_key("sk-hot-secret-2")
        .await?
        .expect("key after currency conversion");
    assert_ne!(converted.spend_limit_nanos, Some(original_limit));
    assert_ne!(
        auth.find_project_by_id(&project.id)
            .await?
            .expect("project after currency conversion")
            .spend_limit_nanos,
        original_project_limit
    );

    // 存储删除接口使用公开模型名；项目白名单仍绑定内部 Route ID。
    config.routes().delete("route-a").await?;
    assert!(auth.list_bound_model_ids(&created.id).await?.is_empty());
    assert!(!auth.model_access_allowed(&created.id, "any-route").await?);

    // Deleting key must invalidate immediately across every lookup.
    api_keys.delete(&created.id).await?;
    assert!(auth.find_api_key("sk-hot-secret-2").await?.is_none());
    assert!(auth.find_api_key_by_id(&created.id).await?.is_none());
    assert!(!auth.model_access_allowed(&created.id, "any-route").await?);
    Ok(())
}

#[tokio::test]
async fn project_policy_changes_and_key_rebinding_refresh_auth_permissions() -> anyhow::Result<()> {
    use crate::db::models::{CreateApiKey, CreateProject, UpdateApiKey, UpdateProject};

    let (_directory, _pool, source) = source().await?;
    let config = RuntimeConfig::attach(source).await?;
    let route_id = auth_route(&config).await?;
    let projects = config.projects().expect("projects");
    let keys = config.api_keys().expect("api keys");
    let auth = config.auth().expect("auth");
    let restricted = projects
        .create(CreateProject {
            name: "restricted".into(),
            allow_all_models: Some(false),
            model_ids: vec![route_id.clone()],
            ..Default::default()
        })
        .await?;
    let unrestricted = projects
        .create(CreateProject {
            name: "unrestricted".into(),
            allow_all_models: Some(true),
            ..Default::default()
        })
        .await?;
    let key = keys
        .create(
            None,
            CreateApiKey {
                name: "moving key".into(),
                project_id: Some(restricted.id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let sibling = keys
        .create(
            None,
            CreateApiKey {
                name: "remaining key".into(),
                project_id: Some(restricted.id.clone()),
                ..Default::default()
            },
        )
        .await?;

    assert_eq!(
        auth.find_api_key(&key.token).await?.unwrap().project_id,
        restricted.id
    );
    assert_eq!(
        auth.find_api_key_by_id(&key.id).await?.unwrap().project_id,
        restricted.id
    );
    assert_eq!(
        auth.list_bound_model_ids(&key.id).await?,
        vec![route_id.clone()]
    );
    assert!(auth.model_access_allowed(&sibling.id, &route_id).await?);
    assert!(!auth.model_access_allowed(&key.id, "unbound-model").await?);

    keys.update(
        &key.id,
        UpdateApiKey {
            project_id: Some(unrestricted.id.clone()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        auth.find_api_key(&key.token).await?.unwrap().project_id,
        unrestricted.id
    );
    assert_eq!(
        auth.find_api_key_by_id(&key.id).await?.unwrap().project_id,
        unrestricted.id
    );
    assert!(auth.list_bound_model_ids(&key.id).await?.is_empty());
    assert!(auth.model_access_allowed(&key.id, "unbound-model").await?);
    assert_eq!(
        auth.list_bound_model_ids(&sibling.id).await?,
        vec![route_id.clone()]
    );
    assert!(
        !auth
            .model_access_allowed(&sibling.id, "unbound-model")
            .await?
    );

    projects
        .update(
            &unrestricted.id,
            UpdateProject {
                allow_all_models: Some(false),
                model_ids: Some(vec![route_id.clone()]),
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    let policy = auth.find_project_by_id(&unrestricted.id).await?.unwrap();
    assert!(!policy.is_enabled);
    assert!(!policy.allow_all_models);
    assert!(!auth.model_access_allowed(&key.id, "unbound-model").await?);
    assert!(auth.model_access_allowed(&key.id, &route_id).await?);
    assert_eq!(
        auth.list_bound_model_ids(&key.id).await?,
        vec![route_id.clone()]
    );

    projects
        .update(
            &unrestricted.id,
            UpdateProject {
                model_ids: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?;
    assert!(auth.list_bound_model_ids(&key.id).await?.is_empty());
    assert!(!auth.model_access_allowed(&key.id, &route_id).await?);
    assert!(auth.model_access_allowed(&sibling.id, &route_id).await?);

    let overrides = serde_json::json!({"redaction": {"enabled": false}});
    projects
        .update_feature_overrides(&unrestricted.id, overrides.clone())
        .await?;
    assert_eq!(
        auth.find_project_by_id(&unrestricted.id)
            .await?
            .unwrap()
            .feature_overrides_json,
        overrides
    );
    keys.delete(&key.id).await?;
    projects.delete(&unrestricted.id).await?;
    assert!(auth.find_project_by_id(&unrestricted.id).await?.is_none());
    assert!(auth.find_api_key(&key.token).await?.is_none());
    assert!(auth.find_api_key_by_id(&key.id).await?.is_none());
    assert!(!auth.model_access_allowed(&key.id, &route_id).await?);
    Ok(())
}
