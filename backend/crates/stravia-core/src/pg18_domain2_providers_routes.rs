use crate::{
    db::models::UpsertOAuthCredential,
    storage::traits::{BindingChanges, ProviderConnectionCheckWrite},
    thinking::generate_thinking_level_map,
};
use crate::{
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
};
use anyhow::{Context, Result};
use serde_json::json;
use stravia_core_test_support::Pg18V2TestDb;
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
    let (first, second) = tokio::try_join!(
        providers.mark_credential_invalid(id, expected),
        providers.mark_credential_invalid(id, expected)
    )?;
    assert_ne!(first, second);
    assert!(
        !providers
            .mark_credential_invalid("absent", expected)
            .await?
    );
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
    let empty = store
        .insert_provider_cost_plan(&plan(50), Some(50))
        .await
        .expect_err("empty interval");
    assert_eq!(empty.to_string(), "invalid cost plan window");
    let nested = store
        .insert_provider_cost_plan(&plan(250), Some(300))
        .await
        .expect_err("overlap accepted");
    assert!(
        matches!(nested.downcast_ref::<DbError>(),Some(DbError::ExclusionViolation{constraint:Some(c),..}) if c=="uq_provider_cost_plans_window")
    );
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

// 旧来源快照没有输出模态或标签，写入后按 v2 声明保留搜索用途和原始限额。
fn stored_source_metadata(id: &str) -> Option<ProviderModelMetadata> {
    model(id)
        .source_metadata
        .map(|source| ProviderModelMetadata {
            schema_version: 2,
            operations: vec![ModelOperation::WebSearch],
            ..source
        })
}

fn change_for(p: &crate::db::models::Provider) -> ModelChangeRecord {
    ModelChangeRecord {
        id: String::new(),
        provider_id: p.id.clone(),
        provider_name: p.name.clone(),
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
    assert!(matches!(
        models.create(model(id), Some(change_for(&p))).await?,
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
    assert_eq!(current.source_metadata, stored_source_metadata(id));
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
    // 直接删除会被 RESTRICT 拒绝，Store 必须先处理关联目标。
    let restricted = sqlx::query("DELETE FROM providers WHERE id=$1")
        .bind(&a.id)
        .execute(db.pool().primary())
        .await
        .expect_err("referenced provider removed");
    let cause = restricted
        .as_database_error()
        .context("restrict violation")?;
    assert_eq!(cause.code().as_deref(), Some("23001"));
    assert_eq!(cause.constraint(), Some("model_backends_provider_id_fkey"));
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
    sqlx::query("UPDATE worker_models SET capabilities_json=jsonb_set(capabilities_json,'{extra,space_id}',to_jsonb('space-changed'::text))").execute(pool).await?;
    let edit = |purpose, is_enabled| PutRoute {
        id: Some(embedding.id.clone()),
        purpose: Some(purpose),
        targets: None,
        is_enabled,
        ..route("embed", vec![])
    };
    let mismatch = routes
        .put(edit(RoutePurpose::Embedding, true))
        .await
        .err()
        .context("space drift accepted")?;
    assert!(
        mismatch
            .downcast_ref::<crate::storage::RouteSpaceMismatch>()
            .is_some()
    );
    routes.put(edit(RoutePurpose::Embedding, false)).await?;
    assert_eq!(
        routes.text_space_id(&embedding.id).await?.as_deref(),
        Some("space-e")
    );
    routes.put(edit(RoutePurpose::Inference, false)).await?;
    assert!(routes.text_space_id(&embedding.id).await?.is_none());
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
    web.record_test_result(
        id,
        crate::storage::traits::ProviderTestResult {
            success: true,
            tested_at: chrono::Utc::now().to_rfc3339(),
        },
    )
    .await?;
    let settings = crate::db::models::WebAccessSettings {
        search_provider_ids: vec![id.clone()],
        fetch_provider_ids: vec![id.clone()],
        ..Default::default()
    };
    web.save_settings(&settings).await?;
    assert_eq!(
        web.load_settings().await?.search_provider_ids,
        settings.search_provider_ids
    );
    let runtime = web.load_runtime_config("absent").await?;
    assert_eq!(
        runtime.settings.fetch_provider_ids,
        settings.fetch_provider_ids
    );
    assert_eq!(runtime.web_providers[0].last_test_success, Some(true));
    web.delete(id).await?;
    assert!(web.load_settings().await?.fetch_provider_ids.is_empty());
    assert!(web.list().await?.is_empty());
    db.cleanup().await
}

async fn wait_for_writer(
    conn: &mut <sqlx::Postgres as sqlx::Database>::Connection,
    chain: bool,
) -> Result<()> {
    // 以数据库实际的阻塞关系为准，不依赖任务调度顺序或固定等待时间。
    tokio::time::timeout(std::time::Duration::from_secs(5),async {
        loop {
            let ready:bool=sqlx::query_scalar("SELECT EXISTS (
                SELECT 1 FROM pg_locks a WHERE NOT a.granted AND pg_backend_pid()=ANY(pg_blocking_pids(a.pid))
                AND (NOT $1 OR EXISTS (SELECT 1 FROM pg_locks b WHERE NOT b.granted AND a.pid=ANY(pg_blocking_pids(b.pid)))))")
                .bind(chain).fetch_one(&mut *conn).await?;
            if ready {return Ok::<_,anyhow::Error>(());}
            tokio::task::yield_now().await;
        }
    }).await?
}

fn web_input() -> CreateWebProvider {
    CreateWebProvider {
        name: "alpha".into(),
        kind: "search".into(),
        api_key: None,
        proxy_mode: "system".into(),
        config: None,
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn web_delete_and_same_name_creation_lock_settings_first() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let web = store.web_providers();
    let current = web.create(web_input()).await?;
    // 在普通创建持有共享父锁后启动删除。若先删除子行，此处的同名插入就会闭合等待环。
    let mut creation = db.pool().primary().begin().await?;
    sqlx::query("SELECT name FROM settings WHERE name='web_access_search_provider_ids' FOR SHARE")
        .fetch_one(&mut *creation)
        .await?;
    let insert = async {
        wait_for_writer(&mut creation, false).await?;
        let result = sqlx::query(
            "INSERT INTO web_providers(id,name,kind) VALUES ('other','alpha','search')",
        )
        .execute(&mut *creation)
        .await;
        creation.rollback().await?;
        let error = result.expect_err("concurrent deletion unexpectedly visible");
        let cause = error.as_database_error().context("database conflict")?;
        assert_eq!(cause.code().as_deref(), Some("23505"));
        assert_eq!(cause.constraint(), Some("idx_web_providers_name_lower"));
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(web.delete(&current.id), insert)?;
    // 反向交错：删除已拿到父锁、被子行阻塞，普通与单例创建都必须等删除提交。
    for singleton in [false, true] {
        let old = web.create(web_input()).await?;
        let mut gate = db.pool().primary().begin().await?;
        sqlx::query("SELECT id FROM web_providers WHERE id=$1 FOR UPDATE")
            .bind(&old.id)
            .fetch_one(&mut *gate)
            .await?;
        let competing = async {
            wait_for_writer(&mut gate, false).await?;
            let release = async {
                wait_for_writer(&mut gate, true).await?;
                gate.commit().await?;
                Ok::<_, anyhow::Error>(())
            };
            let (_, new) =
                tokio::try_join!(release, web.create_with_policy(web_input(), singleton))?;
            Ok::<_, anyhow::Error>(new)
        };
        let (_, new) = tokio::try_join!(web.delete(&old.id), competing)?;
        assert_ne!(new.id, old.id);
        web.delete(&new.id).await?;
    }
    sqlx::query("DELETE FROM settings WHERE name LIKE 'web_access_%'")
        .execute(db.pool().primary())
        .await?;
    web.create_with_policy(web_input(), true).await?;
    web.save_settings(&Default::default()).await?;
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn model_suspension_uses_latest_evidence_and_longest_deadline() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let providers = store.providers();
    let p = providers.create(input("allowance")).await?;
    let id = &p.id;
    store.provider_models().create(model(id), None).await?;
    let version = ProviderCredentialVersion {
        provider_revision: p.revision,
        oauth_status_version: None,
    };
    assert!(
        providers
            .allowance_credentials_current(id, version, None)
            .await?
    );
    let record =
        |observed, until| providers.record_model_allowance_suspension(id, "model", observed, until);
    let resume = |through| providers.resume_model_allowance_suspensions(id, version, None, through);
    let end = chrono::Utc::now().timestamp_millis() + 60000;
    record(10_000_000, 20_000).await?;
    record(30_000_000, end).await?;
    assert!(!resume(25_000_000).await?);
    record(40_000_000, 40_000).await?;
    record(50_000_000, 49_000).await?;
    assert!(!resume(49_999_999).await?);
    assert_eq!(
        providers.model_allowance_suspensions().await?[id]["model"],
        end
    );
    assert!(resume(50_000_000).await?);
    record(60_000_000, 60_000).await?;
    assert!(!resume(60_000_000).await?);
    record(70_000_000, end).await?;
    providers
        .clear_model_allowance_suspensions(id, Some("model"), 69_999_999)
        .await?;
    assert!(
        providers
            .model_allowance_suspensions()
            .await?
            .contains_key(id)
    );
    providers
        .clear_model_allowance_suspensions(id, None, 70_000_000)
        .await?;
    assert!(providers.model_allowance_suspensions().await?.is_empty());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn naive_utc_inputs_are_independent_of_session_timezone() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool =
        stravia_db::DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?;
    sqlx::query("SET TIME ZONE 'Asia/Shanghai'")
        .execute(pool.primary())
        .await?;
    let store = Pg18DomainStore::new(pool.clone());
    let p = store.providers().create(input("utc")).await?;
    let plan = ProviderCostPlan {
        id: "utc".into(),
        provider_id: p.id.clone(),
        effective_from: 0,
        basis: CostBasis::Usage,
        period: None,
        price: None,
        price_currency: None,
        created_at: "2026-04-01 12:00:00".into(),
    };
    store.insert_provider_cost_plan(&plan, None).await?;
    let same:bool=sqlx::query_scalar("SELECT created_at='2026-04-01 12:00:00+00'::timestamptz FROM provider_cost_plans WHERE id='utc'").fetch_one(pool.primary()).await?;
    assert!(same);
    let state = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some(plan.created_at),
        triggered_keys: vec![],
        earliest_reset_at: None,
        evidence_completed_at: 100,
    };
    let version = ProviderCredentialVersion {
        provider_revision: p.revision,
        oauth_status_version: None,
    };
    assert!(
        store
            .providers()
            .write_allowance_suspension(&p.id, version, &state, &[])
            .await?
    );
    assert_eq!(
        store
            .providers()
            .allowance_suspension(&p.id)
            .await?
            .context("suspension")?
            .suspended_at
            .as_deref(),
        Some("2026-04-01T12:00:00Z")
    );
    let changes = store.provider_models();
    let now = chrono::Utc::now();
    let mut first = change_for(&p);
    first.id = "first".into();
    first.checked_at = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let mut second = first.clone();
    second.id = "second".into();
    second.checked_at = (now - chrono::Duration::minutes(1)).to_rfc3339();
    store
        .routes()
        .put_batch(
            vec![],
            BindingChanges {
                model_changes: vec![first, second],
                ..Default::default()
            },
        )
        .await?;
    let filter = ModelChangeQuery {
        limit: Some(1),
        source: Some(ModelChangeSource::ManualChange),
        provider_id: Some(p.id.clone()),
        ..Default::default()
    };
    let page = changes.list_changes(filter.clone()).await?;
    assert_eq!(page.records[0].id, "first");
    store.providers().delete(&p.id).await?;
    let page = changes
        .list_changes(ModelChangeQuery {
            cursor: Some(page.next_cursor.context("cursor")?),
            ..filter
        })
        .await?;
    assert_eq!(page.records[0].id, "second");
    assert!(page.records[0].provider_deleted);
    changes
        .prune_changes(
            &(now - chrono::Duration::seconds(30))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        )
        .await?;
    assert!(
        changes
            .get_change("first")
            .await?
            .context("first")?
            .provider_deleted
    );
    assert!(changes.get_change("second").await?.is_none());
    assert_eq!(
        changes
            .prune_changes("")
            .await
            .expect_err("blank time")
            .to_string(),
        "invalid UTC timestamp"
    );
    pool.close().await;
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn generic_change_filters_scan_their_gin_indexes() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool =
        stravia_db::DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?;
    let conn = pool.primary();
    let store = Pg18DomainStore::new(pool.clone());
    // 模拟大量历史记录。限制普通顺序/有序扫描，验证 generic plan 中两个 GIN 路径均可用。
    sqlx::query("INSERT INTO model_changes(provider_id,checked_at,source,change_types,search_text,record_json)
        SELECT 'catalog',now(),'manual_change',ARRAY['added'],'catalog model','{}' FROM generate_series(1,20000)")
        .execute(conn).await?;
    sqlx::query("VACUUM ANALYZE model_changes")
        .execute(conn)
        .await?;
    sqlx::query("SET plan_cache_mode=force_generic_plan")
        .execute(conn)
        .await?;
    sqlx::query("SET enable_indexscan=off")
        .execute(conn)
        .await?;
    sqlx::query("SET enable_seqscan=off").execute(conn).await?;
    for filter in [
        ModelChangeQuery {
            q: Some("unmatched".into()),
            ..Default::default()
        },
        ModelChangeQuery {
            change_type: Some(ModelChangeType::Restored),
            ..Default::default()
        },
    ] {
        assert!(
            store
                .provider_models()
                .list_changes(filter)
                .await?
                .records
                .is_empty()
        );
    }
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(conn)
        .await?;
    let used:Vec<String>=sqlx::query_scalar("SELECT indexrelname::text FROM pg_stat_user_indexes WHERE relname='model_changes' AND idx_scan>0").fetch_all(conn).await?;
    for name in [
        "idx_model_changes_change_types",
        "idx_model_changes_search_trgm",
    ] {
        assert!(
            used.iter().any(|index| index == name),
            "missing {name}: {used:?}"
        );
    }
    pool.close().await;
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn list_order_uses_timestamp_precision_then_id() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    for (id, micros) in [("z", 1_i32), ("a", 2), ("b", 2)] {
        sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key,created_at) VALUES ($1,$1,'openai','https://example.invalid','','2026-01-01 00:00:00+00'::timestamptz+$2*interval '1 microsecond')").bind(id).bind(f64::from(micros)).execute(pool).await?;
    }
    sqlx::query(
        "INSERT INTO models(id,model_id,created_at) SELECT id,id,created_at FROM providers",
    )
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO web_providers(id,name,kind,created_at) SELECT id,name,'search',created_at FROM providers").execute(pool).await?;
    let expected = ["b", "a", "z"];
    assert_eq!(
        store
            .providers()
            .list()
            .await?
            .into_iter()
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        store
            .routes()
            .list()
            .await?
            .into_iter()
            .map(|p| p.id.to_string())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        store
            .web_providers()
            .list()
            .await?
            .into_iter()
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        store
            .web_providers()
            .load_runtime_config("absent")
            .await?
            .web_providers
            .into_iter()
            .map(|p| p.id)
            .collect::<Vec<_>>(),
        expected
    );
    db.cleanup().await
}

fn oauth() -> UpsertOAuthCredential {
    UpsertOAuthCredential {
        driver_key: "driver".into(),
        scheme: "authorization_code".into(),
        access_token: String::new(),
        refresh_token: None,
        expires_at: None,
        resource_url: None,
        subject_id: None,
        scopes: None,
        meta: None,
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn provider_config_normalization_conflicts_and_oauth_generation() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let providers = store.providers();
    assert!(store.vendor_recovery_kinds("absent").await?.is_empty());
    for (name, raw) in [("blank", "  "), ("null", "null")] {
        let p = providers
            .create(CreateProviderRecord {
                adapter_credentials: raw.into(),
                vendor_options: raw.into(),
                ..input(name)
            })
            .await?;
        assert!(p.adapter_credentials == "{}" && p.vendor_options == "{}");
    }
    for raw in ["[", "[]"] {
        let error = providers
            .create(CreateProviderRecord {
                adapter_credentials: raw.into(),
                ..input("invalid")
            })
            .await
            .err()
            .context("bad config accepted")?;
        assert_eq!(
            error.to_string(),
            "Provider configuration must be a JSON object"
        );
    }
    let p = providers.create(input("auth")).await?;
    let id = &p.id;
    let error = providers
        .update(
            id,
            UpdateProvider {
                name: Some("  BLANK  ".into()),
                ..Default::default()
            },
        )
        .await
        .err()
        .context("duplicate rename")?;
    assert!(
        matches!(error.downcast_ref::<DbError>(),Some(DbError::UniqueViolation{constraint:Some(c),..}) if c=="idx_providers_name_lower")
    );
    // SQL NULL 和 JSON null 不同：前者会违反 DDL，后者在 Store 边界归一为对象。
    let null = sqlx::query("UPDATE providers SET vendor_options=NULL WHERE id=$1")
        .bind(id)
        .execute(db.pool().primary())
        .await
        .expect_err("SQL NULL accepted");
    assert_eq!(
        null.as_database_error()
            .context("not-null violation")?
            .code()
            .as_deref(),
        Some("23502")
    );
    let check = store
        .replace_vendor_recovery_kinds(id, &["unknown".into()])
        .await
        .expect_err("unknown recovery kind");
    assert!(
        matches!(check.downcast_ref::<DbError>(), Some(DbError::CheckViolation{constraint:Some(c),..}) if c=="providers_vendor_recovery_kinds_check")
    );
    let bound = providers.bind_oauth(id, p.revision, oauth()).await?;
    assert_eq!(bound.revision, p.revision + 1);
    let credential = store
        .oauth_credentials()
        .get(id)
        .await?
        .context("binding")?;
    let version = ProviderCredentialVersion {
        provider_revision: bound.revision,
        oauth_status_version: Some(credential.status_version),
    };
    assert!(
        providers
            .allowance_credentials_current(id, version, Some(&credential.connection_id))
            .await?
    );
    let result = ProviderConnectionCheckWrite {
        success: true,
        credentials_verified: true,
    };
    assert!(
        providers
            .record_test_result(id, version, result.clone())
            .await?
    );
    assert!(!providers.record_test_result(id, version, result).await?);
    assert_eq!(
        providers
            .get(id)
            .await?
            .context("provider")?
            .last_test_success,
        Some(true)
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn reconciliation_retains_source_limits_and_refreshes_maps_and_cost_rules() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let models = store.provider_models();
    let p = store.providers().create(input("discovery")).await?;
    let id = &p.id;
    let mut imported = model(id);
    imported.metadata = imported.source_metadata.clone().context("source")?;
    let invalid = models
        .create(imported.clone(), None)
        .await
        .err()
        .context("invalid local limit accepted")?;
    assert_eq!(
        invalid.to_string(),
        "Provider Model limit.output cannot exceed limit.context"
    );
    imported.source_kind = ProviderModelSourceKind::Discovered;
    imported.snapshot_state = SnapshotState::Imported {
        source: SourceStamp::Discovery,
        pinned: Default::default(),
    };
    let mut metadata = imported.metadata.clone();
    let source = stored_source_metadata(id);
    let mut target = CreateTarget::provider(id, "model");
    target.thinking_level_map = generate_thinking_level_map(&metadata);
    models
        .apply_reconciliation(
            id,
            ProviderModelReconciliation {
                inserts: vec![imported],
                expected_provider: Some(p.clone()),
                ..Default::default()
            },
            &|_, _, _| Ok(()),
        )
        .await?;
    store.routes().put(route("bound", vec![target])).await?;
    metadata.reasoning_efforts = Some(vec!["high".into()]);
    metadata.cost = Some(ModelCost {
        context_over_200k: Some(PriceComponents {
            input: Some(rust_decimal::Decimal::ONE),
            ..Default::default()
        }),
        ..Default::default()
    });
    let generated = generate_thinking_level_map(&metadata);
    let update = ProviderModelPresenceUpdate {
        model_id: "model".into(),
        expected_revision: 1,
        snapshot_state: None,
        metadata_source_provider_id: None,
        presence: ProviderModelPresence::Present,
        lifecycle_status: None,
        metadata: Some(metadata),
        source_metadata: None,
        generated_thinking_level_map: Some(generated.clone()),
    };
    let summary = ProviderModelSyncSummary {
        added: 0,
        missing: 0,
        restored: 0,
        deprecated: 0,
        checked_at: chrono::Utc::now().to_rfc3339(),
        source: ModelChangeSource::AutomaticSync,
        record_id: None,
        deprecation_cleared: 0,
        specification_updated: 1,
        outcome: ModelChangeOutcome::Success,
        error: None,
    };
    let changes = ProviderModelReconciliation {
        updates: vec![update],
        expected_provider: Some(p.clone()),
        expected_revisions: vec![("model".into(), 1)],
        sync_summary: Some(summary.clone()),
        ..Default::default()
    };
    models
        .apply_reconciliation(id, changes.clone(), &|_, _, _| Ok(()))
        .await?;
    let stale = models
        .apply_reconciliation(id, changes, &|_, _, _| Ok(()))
        .await
        .expect_err("stale revision");
    assert_eq!(
        stale.to_string(),
        "Provider Model has changed while synchronizing discovered models"
    );
    assert_eq!(
        store.routes().get("bound").await?.context("route")?.targets[0].thinking_level_map,
        generated
    );
    let saved = models.get(id, "model").await?.context("model")?;
    assert_eq!(saved.metadata.effective_output(), Some(1024));
    assert_eq!(saved.source_metadata, source);
    assert_eq!(saved.cost_rules, saved.metadata.cost_rules());
    assert_eq!(saved.cost_rules.len(), 1);
    assert_eq!(
        models.list_for_provider(id).await?[0].cost_rules,
        saved.cost_rules
    );
    assert!(!models.set_automatic_sync(id, false).await?.automatic_sync);
    let states = models.list_sync_states(std::slice::from_ref(id)).await?;
    assert_eq!(states[id].last_check.as_ref(), Some(&summary));
    assert_eq!(models.count_by_provider().await?[id].available, 1);
    assert!(models.available_model_ids_by_provider().await?[id].contains("model"));
    assert!(matches!(
        models
            .update_selection_policy(
                id,
                "model",
                ProviderModelSelectionPolicy::ForceDisabled,
                2,
                None
            )
            .await?,
        ProviderModelMutation::Applied(_)
    ));
    assert_eq!(models.count_by_provider().await?[id].available, 0);
    assert!(
        !models
            .available_model_ids_by_provider()
            .await?
            .contains_key(id)
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn binding_publication_rollback_append_and_restore_are_atomic() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let routes = store.routes();
    let models = store.provider_models();
    let p = input("batch").into_provider("batch".into());
    let batch = |publication| BindingChanges {
        connection: Some((p.clone(), Some(oauth()))),
        models: vec![model(&p.id)],
        model_changes: vec![change_for(&p)],
        publication,
        ..Default::default()
    };
    let original = || route("batch", vec![CreateTarget::provider(&p.id, "model")]);
    let cancelled = crate::storage::pg18::cancelled_binding_publication()?;
    let error = routes
        .put_batch(vec![original()], batch(Some(cancelled)))
        .await
        .expect_err("cancelled publication accepted");
    assert_eq!(
        error.to_string(),
        "vendor result can no longer be published"
    );
    assert!(store.providers().get(&p.id).await?.is_none());
    assert!(store.oauth_credentials().get(&p.id).await?.is_none());
    assert!(routes.list().await?.is_empty());
    assert!(models.list_for_provider(&p.id).await?.is_empty());
    assert!(
        models
            .list_changes(Default::default())
            .await?
            .records
            .is_empty()
    );
    routes.put_batch(vec![original()], batch(None)).await?;
    let current = routes.get("batch").await?.context("created route")?;
    let other = store.providers().create(input("destination")).await?;
    let append = PutRoute {
        id: Some(current.id),
        ..route("batch", vec![CreateTarget::provider(&other.id, "model")])
    };
    let restore = RestoreProviderModel {
        metadata: model(&p.id).metadata,
        snapshot_state: SnapshotState::Local,
        expected_revision: 1,
        generated_thinking_level_map: None,
    };
    let (_, restored) = tokio::try_join!(
        routes.put_batch(
            vec![append],
            BindingChanges {
                append_to: Some(other.id),
                ..Default::default()
            }
        ),
        models.restore(&p.id, "model", restore, &|_, _, _| Ok(()), &|| Ok(()))
    )?;
    assert!(matches!(restored, ProviderModelRestore::Applied { .. }));
    assert_eq!(
        routes
            .get("batch")
            .await?
            .context("appended")?
            .targets
            .len(),
        2
    );
    let (deleted, written) = tokio::join!(
        store.providers().delete(&p.id),
        routes.put(route(
            "racing",
            vec![CreateTarget::provider(&p.id, "model")]
        ))
    );
    deleted?;
    if let Err(error) = written {
        assert!(
            matches!(error.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="model_backends_provider_id_fkey")
        );
    }
    assert!(routes.get("racing").await?.is_none());
    assert_eq!(
        routes
            .get("batch")
            .await?
            .context("remaining")?
            .targets
            .len(),
        1
    );
    db.cleanup().await
}
