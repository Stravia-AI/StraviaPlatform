use anyhow::{Context, Result};
use serde_json::json;
use stravia_core::{
    db::models::{
        AllowanceSuspensionState, CreateProviderRecord, CreateTarget, CreateWebProvider,
        ProviderAccountHoldEvidence, ProviderCredentialVersion, PutRoute, RoutePurpose,
        UpdateProvider, UpdateWebProvider,
    },
    pricing::CostBasis,
    provider_models::*,
    storage::{
        pg18::Pg18DomainStore,
        traits::{ProviderCostPlan, WebProviderConflict},
    },
    test_support::Pg18V2TestDb,
};
use stravia_runtime_contract::db::DbError;
use stravia_worker_contract::{ENGINE_ID_LLAMA_CPP, ModelCapabilityMetadata, ModelPurposeKind};

fn input(name: &str) -> CreateProviderRecord {
    CreateProviderRecord {
        name: name.into(),
        vendor: None,
        protocol: "openai".into(),
        base_url: "https://example.invalid".into(),
        preset_key: None,
        channel: None,
        models_source: None,
        static_models: None,
        api_key: String::new(),
        adapter_credentials: json!({"enabled":true}).to_string(),
        vendor_options: json!({"nested":[1,2]}).to_string(),
        auth_mode: "apikey".into(),
        proxy_mode: "system".into(),
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn providers_credentials_guards_and_temporal_costs() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let providers = store.providers();
    let p = providers.create(input(" Provider ")).await?;
    let id = &p.id;
    assert!(
        serde_json::from_str::<serde_json::Value>(&p.adapter_credentials)?
            == json!({"enabled":true})
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&p.vendor_options)?,
        json!({"nested":[1,2]})
    );
    let duplicate = providers
        .create(input("  PROVIDER"))
        .await
        .err()
        .context("duplicate accepted")?;
    assert!(
        matches!(duplicate.downcast_ref::<DbError>(),Some(DbError::UniqueViolation{constraint:Some(c),..}) if c=="idx_providers_name_lower")
    );
    assert!(providers.exists_by_name(" provider ", None).await?);
    let keys = vec!["daily".to_owned(), "weekly".to_owned()];
    providers
        .replace_guarded_allowance_keys(id, &[keys[1].clone(), keys[0].clone(), keys[1].clone()])
        .await?;
    assert_eq!(providers.guarded_allowance_keys(id).await?, keys);
    store
        .replace_vendor_recovery_kinds(id, &["options".into(), "models".into()])
        .await?;
    assert_eq!(
        store.vendor_recovery_kinds(id).await?,
        ["models", "options"]
    );
    let expected = ProviderCredentialVersion {
        provider_revision: p.revision,
        oauth_status_version: None,
    };
    let evidence = ProviderAccountHoldEvidence {
        provider_revision: p.revision,
        oauth_connection_id: None,
        started_at_micros: 101,
        reason: stravia_vendor_sdk::AccountHoldReason::AppealRequired,
        source_operation: "test".into(),
        account_label: None,
        action_url: None,
        learn_more_url: None,
    };
    assert!(providers.record_account_hold(id, &evidence).await?);
    assert!(!providers.resolve_verified_account_hold(id, 102).await?);
    assert!(providers.clear_account_hold(id, 103).await?);
    assert!(!providers.record_account_hold(id, &evidence).await?);
    assert_eq!(
        providers
            .account_hold(id)
            .await?
            .context("hold watermark")?
            .cleared_at_micros,
        103
    );
    let state = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some("2026-10-02T00:00:00Z".into()),
        triggered_keys: keys.clone(),
        earliest_reset_at: Some(1000),
        evidence_completed_at: 100,
    };
    assert!(
        providers
            .write_allowance_suspension(id, expected, &state, &keys)
            .await?
    );
    assert!(
        !providers
            .write_allowance_suspension(id, expected, &state, &keys)
            .await?
    );
    assert_eq!(providers.allowance_suspension(id).await?, Some(state));
    providers.replace_guarded_allowance_keys(id, &[]).await?;
    assert!(
        !providers
            .allowance_suspended_provider_ids()
            .await?
            .contains(id)
    );
    assert!(providers.mark_credential_invalid(id, expected).await?);
    assert!(!providers.mark_credential_invalid(id, expected).await?);
    let marked = providers.get(id).await?.context("missing provider")?;
    assert_eq!(marked.credential_status, "invalid");
    assert_eq!(marked.revision, p.revision + 1);
    providers.clear_credential_invalid(id).await?;
    providers.clear_credential_invalid(id).await?;
    let updated = providers
        .update(
            id,
            UpdateProvider {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(updated.revision, p.revision + 3);
    assert_eq!(updated.credential_status, "ok");
    assert_eq!(providers.list().await?[0].name, "renamed");
    let plan = |start: i64| ProviderCostPlan {
        id: start.to_string(),
        provider_id: id.clone(),
        effective_from: start,
        basis: CostBasis::Subscription,
        period: None,
        price: None,
        price_currency: None,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    store
        .insert_provider_cost_plan(&plan(100), Some(200))
        .await?;
    store.insert_provider_cost_plan(&plan(200), None).await?;
    let overlap = store
        .insert_provider_cost_plan(&plan(150), Some(201))
        .await
        .expect_err("overlap accepted");
    assert!(
        matches!(overlap.downcast_ref::<DbError>(),Some(DbError::ExclusionViolation{constraint:Some(c),..}) if c=="uq_provider_cost_plans_window")
    );
    assert_eq!(
        providers.get(id).await?.context("provider")?.cost_basis,
        CostBasis::Subscription
    );
    providers.delete(id).await?;
    assert!(providers.get(id).await?.is_none());
    let history: Vec<String> = sqlx::query_scalar(
        "SELECT basis FROM provider_cost_plans WHERE provider_id=$1 ORDER BY effective_from",
    )
    .bind(id)
    .fetch_all(db.pool().primary())
    .await?;
    assert_eq!(history, ["subscription", "subscription", "usage"]);
    db.cleanup().await
}

fn model(id: &str) -> NewProviderModelRecord {
    NewProviderModelRecord {
        provider_id: id.into(),
        model_id: "model".into(),
        source_kind: ProviderModelSourceKind::Manual,
        snapshot_state: SnapshotState::Local,
        source_metadata: Some(ProviderModelMetadata {
            limit: Some(ModelLimit {
                context: Some(1024),
                output: Some(2048),
            }),
            ..Default::default()
        }),
        metadata_source_provider_id: None,
        presence: ProviderModelPresence::Present,
        selection_policy: ProviderModelSelectionPolicy::Auto,
        metadata: ProviderModelMetadata {
            name: Some("Catalog".into()),
            ..Default::default()
        },
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn catalog_alias_restore_revision_and_change_search() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let models = store.provider_models();
    let p = store.providers().create(input("catalog")).await?;
    let id = &p.id;
    let change = ModelChangeRecord {
        id: String::new(),
        provider_id: id.clone(),
        provider_name: p.name,
        provider_deleted: false,
        source: ModelChangeSource::ManualChange,
        checked_at: chrono::Utc::now().to_rfc3339(),
        outcome: ModelChangeOutcome::Success,
        initial_sync: false,
        changes: vec![ModelChangeItem {
            model_id: "model".into(),
            name: "Catalog_100%".into(),
            types: vec![ModelChangeType::ManualAdded],
            specification: vec![],
            before_presence: None,
            after_presence: Some(ProviderModelPresence::Present),
            before_deprecated: None,
            after_deprecated: None,
            before_policy: None,
            after_policy: None,
        }],
        error: None,
    };
    assert!(matches!(
        models.create(model(id), Some(change)).await?,
        ProviderModelMutation::Applied(_)
    ));
    let alias = (id.clone(), "MODEL".to_string());
    let projected = models.route_model_specs(&[alias.clone()].into()).await?;
    assert_eq!(projected[&alias].model_id, "model");
    let query = |q: &str| ModelChangeQuery {
        q: Some(q.into()),
        change_type: Some(ModelChangeType::ManualAdded),
        ..Default::default()
    };
    let page = models.list_changes(query("LOG_100%")).await?;
    assert_eq!(page.records.len(), 1);
    assert!(
        models
            .list_changes(query("log%100"))
            .await?
            .records
            .is_empty()
    );
    let record = &page.records[0];
    let version: i16 =
        sqlx::query_scalar("SELECT uuid_extract_version(id::uuid) FROM model_changes WHERE id=$1")
            .bind(&record.id)
            .fetch_one(db.pool().primary())
            .await?;
    assert_eq!(version, 7);
    assert_eq!(models.get_change(&record.id).await?.as_ref(), Some(record));
    let mut failed = record.clone();
    failed.error = Some("sync failure".into());
    failed.outcome = ModelChangeOutcome::Failure;
    let summary = ProviderModelSyncSummary {
        added: 1,
        missing: 0,
        restored: 0,
        deprecated: 0,
        checked_at: record.checked_at.clone(),
        source: record.source,
        record_id: Some(record.id.clone()),
        deprecation_cleared: 0,
        specification_updated: 0,
        outcome: failed.outcome,
        error: failed.error.clone(),
    };
    models
        .save_sync_failure(id, summary.clone(), failed.clone())
        .await?;
    assert_eq!(models.sync_state(id).await?.last_check, Some(summary));
    assert_eq!(
        models
            .list_changes(ModelChangeQuery {
                change_type: Some(ModelChangeType::SyncFailed),
                ..Default::default()
            })
            .await?
            .records,
        vec![failed]
    );
    let edit = |name: &str| {
        models.update_metadata(
            id,
            "model",
            ProviderModelMetadata {
                name: Some(name.into()),
                ..Default::default()
            },
            SnapshotState::Local,
            1,
        )
    };
    let (left, right) = tokio::try_join!(edit("left"), edit("right"))?;
    assert!(matches!(
        (left, right),
        (
            ProviderModelMutation::Applied(_),
            ProviderModelMutation::Conflict
        ) | (
            ProviderModelMutation::Conflict,
            ProviderModelMutation::Applied(_)
        )
    ));
    let restored = models
        .restore(
            id,
            "model",
            RestoreProviderModel {
                metadata: model(id).metadata,
                snapshot_state: SnapshotState::Local,
                expected_revision: 2,
                generated_thinking_level_map: None,
            },
            &|_, _, _| Ok(()),
            &|| Ok(()),
        )
        .await?;
    assert!(matches!(restored, ProviderModelRestore::Applied { .. }));
    let current = models.get(id, "model").await?.context("restore")?;
    assert_eq!(current.revision, 3);
    assert_eq!(current.source_metadata, model(id).source_metadata);
    let invalid = current.source_metadata.context("source")?;
    let error = models
        .update_metadata(id, "model", invalid, SnapshotState::Local, 3)
        .await
        .err()
        .context("invalid output accepted")?;
    assert!(
        error
            .to_string()
            .contains("limit.output cannot exceed limit.context")
    );
    let end = chrono::Utc::now().timestamp_millis() + 60000;
    let providers = store.providers();
    tokio::try_join!(
        providers.record_model_allowance_suspension(id, "model", 10, end),
        providers.record_model_allowance_suspension(id, "model", 20, end + 100)
    )?;
    assert_eq!(
        providers.model_allowance_suspensions().await?[id]["model"],
        end + 100
    );
    assert!(models.delete_manual(id, "model").await?);
    assert!(models.list_for_provider(id).await?.is_empty());
    assert!(providers.model_allowance_suspensions().await?.is_empty());
    models.prune_changes("2100-01-01T00:00:00Z").await?;
    assert!(models.get_change(&record.id).await?.is_none());
    db.cleanup().await
}

fn route(name: &str, targets: Vec<CreateTarget>) -> PutRoute {
    PutRoute {
        purpose: Some(RoutePurpose::Inference),
        id: None,
        model_id: name.into(),
        display_name: None,
        selection_strategy: "traffic_equalization".into(),
        is_enabled: true,
        targets: Some(targets),
        default_thinking_level: None,
        billing: None,
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn route_targets_reorder_delete_and_embedding_space() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let routes = store.routes();
    let missing = routes
        .put(route(
            "missing",
            vec![CreateTarget::provider("absent", "one")],
        ))
        .await
        .err()
        .context("missing provider accepted")?;
    assert!(
        matches!(missing.downcast_ref::<DbError>(), Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="model_backends_provider_id_fkey")
    );
    assert!(routes.get("missing").await?.is_none());
    let a = store.providers().create(input("first")).await?;
    let b = store.providers().create(input("second")).await?;
    let targets = |x: &str, y: &str| {
        vec![
            CreateTarget {
                priority: Some(9),
                ..CreateTarget::provider(x, "one")
            },
            CreateTarget {
                priority: Some(1),
                ..CreateTarget::provider(y, "one")
            },
        ]
    };
    let created = routes.put(route("chat", targets(&a.id, &b.id))).await?;
    let reorder = |x: &str, y: &str| {
        routes.put(PutRoute {
            id: Some(created.id.clone()),
            ..route("chat", targets(x, y))
        })
    };
    let (left, right) = tokio::try_join!(reorder(&a.id, &b.id), reorder(&b.id, &a.id))?;
    assert_eq!(left.targets[0].id, created.targets[0].id);
    assert_eq!(right.targets[0].id, created.targets[1].id);
    assert_eq!(routes.list_active().await?.len(), 1);
    store.providers().delete(&a.id).await?;
    assert_eq!(
        routes
            .get("chat")
            .await?
            .context("shared route")?
            .targets
            .len(),
        1
    );
    store.providers().delete(&b.id).await?;
    assert!(routes.get("chat").await?.is_none());
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO workers(id,deployment_mode,name,admin_state) VALUES ('w','remote','worker','active')").execute(pool).await?;
    let capability = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::Embedding],
        extra: Some(
            json!({"space_id":"space-e","dimensions":1024,"pooling":"cls","max_input_tokens":512}),
        ),
        ..Default::default()
    };
    sqlx::query("INSERT INTO worker_models(worker_id,engine_id,model_id,install_state,capabilities_json,source_meta_json,last_reported_at) VALUES ('w',$1,'encoder','ready',$2,'{}',now())").bind(ENGINE_ID_LLAMA_CPP).bind(sqlx::types::Json(capability)).execute(pool).await?;
    let embedding = routes
        .put(PutRoute {
            purpose: Some(RoutePurpose::Embedding),
            ..route(
                "embed",
                vec![CreateTarget::worker("w", ENGINE_ID_LLAMA_CPP, "encoder")],
            )
        })
        .await?;
    assert_eq!(
        routes.text_space_id(&embedding.id).await?.as_deref(),
        Some("space-e")
    );
    routes.delete("embed").await?;
    assert!(routes.list().await?.is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM model_backends")
            .fetch_one(pool)
            .await?,
        0
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn web_provider_name_singleton_and_concurrent_patch() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let web = store.web_providers();
    let new = |name: &str| CreateWebProvider {
        name: name.into(),
        kind: "search".into(),
        api_key: None,
        proxy_mode: "system".into(),
        config: Some(serde_json::Value::Null),
    };
    let (a, b) = tokio::join!(
        web.create_with_policy(new("alpha"), true),
        web.create_with_policy(new("beta"), true)
    );
    let (saved, error) = match (a, b) {
        (Ok(p), Err(e)) | (Err(e), Ok(p)) => (p, e),
        _ => anyhow::bail!("singleton creation was not serialized"),
    };
    assert!(matches!(
        error.downcast_ref::<WebProviderConflict>(),
        Some(WebProviderConflict::Singleton)
    ));
    assert!(saved.config_json.is_none());
    let duplicate = web
        .create(new(&format!(" {} ", saved.name.to_uppercase())))
        .await
        .err()
        .context("duplicate accepted")?;
    assert!(matches!(
        duplicate.downcast_ref::<WebProviderConflict>(),
        Some(WebProviderConflict::Name)
    ));
    assert!(
        matches!(duplicate.downcast_ref::<DbError>(),Some(DbError::UniqueViolation{constraint:Some(c),..}) if c=="idx_web_providers_name_lower")
    );
    let id = &saved.id;
    tokio::try_join!(
        web.update(
            id,
            UpdateWebProvider {
                name: Some("updated".into()),
                ..Default::default()
            }
        ),
        web.update(
            id,
            UpdateWebProvider {
                config: Some(Some(json!({"limit":3}))),
                ..Default::default()
            }
        )
    )?;
    let current = web.get(id).await?.context("web provider")?;
    assert_eq!(current.name, "updated");
    assert_eq!(current.config_json.context("config")?.0, json!({"limit":3}));
    web.delete(id).await?;
    assert!(web.list().await?.is_empty());
    db.cleanup().await
}
