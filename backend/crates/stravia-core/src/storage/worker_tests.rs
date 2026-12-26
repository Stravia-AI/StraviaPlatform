use std::sync::Arc;

use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

use super::traits::{
    Storage, WorkerStorage, verify_audio_transcript_derivative_storage_contract,
    verify_worker_storage_contract,
};
use super::{MemoryStorage, PostgresStorage, SqliteStorage};
use crate::error::ResourceInUseError;
use crate::storage::memory_workers::MemoryWorkerRouteBinding;
use stravia_worker::{CreateWorker, NoopWorkerDeleteGuard};

#[tokio::test]
#[ignore = "requires PG 18"]
async fn shared_worker_storage_contract() -> anyhow::Result<()> {
    use super::pg18::Pg18DomainStore;
    use chrono::DateTime;
    use stravia_core_test_support::Pg18V2TestDb;

    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let partitions = stravia_db::PartitionMaintainer::new(pool.clone());
    for spec in stravia_db::CE_MONTHLY_PARTITION_TABLES {
        if spec.parent_table.starts_with("worker_telemetry_") {
            partitions
                .ensure_monthly_partitions(spec, DateTime::UNIX_EPOCH)
                .await?;
        }
    }
    sqlx::query("INSERT INTO artifacts(id,principal,mime_type,size,backend_key,state,expires_at) VALUES('dl-art','user','audio/wav',10,'dl-art','ready',now()+interval '1 hour')").execute(pool).await?;
    verify_worker_storage_contract(
        Arc::new(Pg18DomainStore::new(db.pool().clone())),
        Some("dl-art"),
    )
    .await?;
    db.cleanup().await
}

fn remote_worker_input(name: &str) -> CreateWorker {
    CreateWorker {
        deployment_mode: DeploymentMode::Remote,
        name: name.to_owned(),
        notes: String::new(),
        tags: Vec::new(),
        admin_state: WorkerAdminState::Active,
        node_policy: NodePolicy::default(),
        cost_config_json: None,
    }
}

#[tokio::test]
async fn memory_worker_storage_contract_and_route_blockers() -> anyhow::Result<()> {
    let storage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
    verify_worker_storage_contract(
        Arc::clone(&storage) as Arc<dyn super::traits::WorkerStore>,
        Some("artifact-1"),
    )
    .await?;
    verify_audio_transcript_derivative_storage_contract(
        storage.audio_transcript_derivatives(),
        "source-art-1",
        "deriv-art-1",
        "deriv-art-2",
    )
    .await?;

    // Memory route binding blocker check for delete_worker and worker model uninstall.
    let worker = storage
        .workers()
        .create_worker(remote_worker_input("Bound Worker"))
        .await?;
    storage
        .worker_state
        .write()
        .await
        .route_bindings
        .push(MemoryWorkerRouteBinding {
            route_model_id: "route-gpt-local".to_owned(),
            worker_id: worker.id.clone(),
            worker_engine_id: "llama.cpp".to_owned(),
            worker_model_id: "qwen3-8b".to_owned(),
        });

    let blockers = storage
        .workers()
        .find_worker_model_delete_blockers(&worker.id, "llama.cpp", "qwen3-8b")
        .await?;
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0].kind, "route");
    assert_eq!(blockers[0].label, "route-gpt-local");

    let err = storage
        .workers()
        .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
        .await
        .expect_err("bound worker cannot be deleted");
    let in_use = err
        .downcast_ref::<ResourceInUseError>()
        .expect("ResourceInUseError");
    assert_eq!(in_use.blockers.len(), 1);
    assert_eq!(in_use.blockers[0].id, "route-gpt-local");

    storage.worker_state.write().await.route_bindings.clear();
    assert!(
        storage
            .workers()
            .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_worker_storage_contract_and_on_delete_restrict() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;

    {
        let mut tx = pool.begin_write().await?;
        for artifact_id in ["src-art", "deriv-art-1", "deriv-art-2", "dl-art"] {
            sqlx::query(
                "INSERT INTO artifacts (id, principal, mime_type, size, backend_key, state, created_at, expires_at) \
                 VALUES (?, 'principal-a', 'audio/wav', 128, ?, 'ready', 1000, 9999999999999)",
            )
            .bind(artifact_id)
            .bind(format!("key-{artifact_id}"))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }

    let storage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    verify_worker_storage_contract(Arc::new(storage.as_ref().clone()), Some("dl-art")).await?;
    verify_audio_transcript_derivative_storage_contract(
        storage.audio_transcript_derivatives(),
        "src-art",
        "deriv-art-1",
        "deriv-art-2",
    )
    .await?;

    // Real ON DELETE RESTRICT test against model_backends(backend_kind = 'worker').
    let worker = storage
        .workers()
        .create_worker(remote_worker_input("SQLite Bound Worker"))
        .await?;
    {
        let mut tx = pool.begin_write().await?;
        sqlx::query("INSERT INTO models (id, model_id, purpose) VALUES ('route-row-1', 'local/stt', 'audio_transcription')")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO model_backends (id, model_id, backend_kind, worker_id, worker_engine_id, model) \
             VALUES ('mb-1', 'route-row-1', 'worker', ?, 'whisper.cpp', 'large-v3')",
        )
        .bind(&worker.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }

    let model_blockers = storage
        .workers()
        .find_worker_model_delete_blockers(&worker.id, "whisper.cpp", "large-v3")
        .await?;
    assert_eq!(model_blockers.len(), 1);
    assert_eq!(model_blockers[0].label, "local/stt");

    let err = storage
        .workers()
        .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
        .await
        .expect_err("model_backends reference must block worker delete");
    let in_use = err
        .downcast_ref::<ResourceInUseError>()
        .expect("ResourceInUseError");
    assert_eq!(in_use.blockers.len(), 1);
    assert_eq!(in_use.blockers[0].kind, "route");
    assert_eq!(in_use.blockers[0].id, "local/stt");

    {
        let mut tx = pool.begin_write().await?;
        sqlx::query("DELETE FROM models WHERE id = 'route-row-1'")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    assert!(
        storage
            .workers()
            .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn postgres_worker_storage_contract_and_on_delete_restrict() -> anyhow::Result<()> {
    let Some(url) = std::env::var("DB_URL")
        .ok()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .or_else(|| std::env::var("STRAVIA_TEST_POSTGRES_URL").ok())
    else {
        return Ok(());
    };
    let isolated = crate::test_support::IsolatedPostgresSchema::connect_latest(
        &url,
        "stravia_worker_storage",
        10,
    )
    .await?;

    let result = async {
        let pool = isolated.pool.clone();
        for artifact_id in ["src-art", "deriv-art-1", "deriv-art-2", "dl-art"] {
            sqlx::query(
                "INSERT INTO artifacts (id, principal, mime_type, size, backend_key, state, created_at, expires_at) \
                 VALUES ($1, 'principal-a', 'audio/wav', 128, $2, 'ready', 1000, 9999999999999)",
            )
            .bind(artifact_id)
            .bind(format!("key-{artifact_id}"))
            .execute(&pool)
            .await?;
        }

        let storage = Arc::new(PostgresStorage::from_pool(pool.clone()));
        verify_worker_storage_contract(Arc::new(storage.as_ref().clone()), Some("dl-art")).await?;
        verify_audio_transcript_derivative_storage_contract(
            storage.audio_transcript_derivatives(),
            "src-art",
            "deriv-art-1",
            "deriv-art-2",
        )
        .await?;

        let worker = storage
            .workers()
            .create_worker(remote_worker_input("PG Bound Worker"))
            .await?;
        sqlx::query(
            "INSERT INTO models (id, model_id, purpose) VALUES ('route-row-1', 'pg/stt', 'audio_transcription')",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO model_backends (id, model_id, backend_kind, worker_id, worker_engine_id, model) \
             VALUES ('mb-1', 'route-row-1', 'worker', $1, 'whisper.cpp', 'large-v3')",
        )
        .bind(&worker.id)
        .execute(&pool)
        .await?;

        let model_blockers = storage
            .workers()
            .find_worker_model_delete_blockers(&worker.id, "whisper.cpp", "large-v3")
            .await?;
        assert_eq!(model_blockers.len(), 1);
        assert_eq!(model_blockers[0].label, "pg/stt");

        let err = storage
            .workers()
            .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
            .await
            .expect_err("model_backends reference must block worker delete");
        let in_use = err
            .downcast_ref::<ResourceInUseError>()
            .expect("ResourceInUseError");
        assert_eq!(in_use.blockers.len(), 1);
        assert_eq!(in_use.blockers[0].kind, "route");
        assert_eq!(in_use.blockers[0].id, "pg/stt");

        sqlx::query("DELETE FROM models WHERE id = 'route-row-1'")
            .execute(&pool)
            .await?;
        assert!(
            storage
                .workers()
                .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
                .await?
        );
        Ok(())
    }
    .await;

    isolated.close().await?;
    result
}

async fn verify_polymorphic_route_roundtrip(
    storage: &dyn Storage,
    peer: &dyn Storage,
) -> anyhow::Result<()> {
    use crate::db::identity::TargetDestination;
    use crate::db::models::{
        CreateProviderRecord, CreateTarget, PutRoute, RoutePurpose, TargetConfigMode,
    };

    let cloud = |name: &str| CreateProviderRecord {
        name: name.into(),
        vendor: Some("custom".into()),
        protocol: "openai-compatible".into(),
        base_url: "http://127.0.0.1:9/v1".into(),
        preset_key: None,
        channel: Some("default".into()),
        models_source: None,
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: "{}".into(),
        auth_mode: crate::db::models::default_provider_auth_mode(),
        proxy_mode: "none".into(),
    };
    let provider = storage.providers().create(cloud("Roundtrip Cloud")).await?;
    let worker = storage
        .workers()
        .create_worker(remote_worker_input("Roundtrip Worker"))
        .await?;

    let cases = [
        (RoutePurpose::Inference, "rt-inference", "chat-model", false),
        (RoutePurpose::AudioSpeech, "rt-tts", "kokoro-82m", true),
        (
            RoutePurpose::AudioTranscription,
            "rt-stt",
            "whisper-v3",
            true,
        ),
        (RoutePurpose::ImageGeneration, "rt-image", "sdxl", true),
        (RoutePurpose::WebSearch, "rt-search", "search-model", false),
    ];

    for (purpose, model_id, worker_model, include_worker) in cases {
        let mut targets = vec![CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: "cloud-model".into(),
            enabled: true,
            priority: Some(10),
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: Some(TargetConfigMode::Shared),
            thinking_level_map: Vec::new(),
        }];
        if purpose == RoutePurpose::Inference {
            targets.push(CreateTarget {
                model: "second-cloud-model".into(),
                enabled: false,
                ..targets[0].clone()
            });
        }
        if include_worker {
            targets.push(CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("audiocpp".into()),
                model: worker_model.into(),
                enabled: true,
                priority: Some(20),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: Some(2_500),
                config_mode: Some(TargetConfigMode::Shared),
                thinking_level_map: Vec::new(),
            });
            targets.push(CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("audiocpp".into()),
                model: format!("{worker_model}-disabled"),
                enabled: false,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: Some(0),
                config_mode: Some(TargetConfigMode::Shared),
                thinking_level_map: Vec::new(),
            });
        }

        let created = storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: model_id.into(),
                display_name: Some(format!("Display {model_id}")),
                purpose: Some(purpose),
                selection_strategy: "traffic_equalization".into(),
                is_enabled: true,
                targets: Some(targets),
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        let fetched = storage
            .routes()
            .get(&created.model_id)
            .await?
            .expect("route get roundtrip");
        assert_eq!(fetched.purpose, Some(purpose));
        assert!(fetched.supported_thinking_levels.is_empty());

        if include_worker {
            let enabled_worker = fetched
                .targets
                .iter()
                .find(|t| t.enabled && t.worker_id().is_some())
                .expect("enabled worker target");
            assert_eq!(
                enabled_worker.destination,
                TargetDestination::worker(
                    worker.id.clone().into(),
                    "audiocpp".into(),
                    worker_model.into(),
                )
            );
            assert_eq!(enabled_worker.max_queue_wait_ms, Some(2_500));
            assert!(enabled_worker.thinking_level_map.is_empty());

            let disabled_worker = fetched
                .targets
                .iter()
                .find(|t| !t.enabled && t.worker_id().is_some())
                .expect("disabled worker target");
            assert_eq!(disabled_worker.max_queue_wait_ms, Some(0));
        }
    }

    // 文本用途只绑定节点上已发布的具体变体，不与 Provider 混排。
    use stravia_worker::ReportedWorkerModel;
    use stravia_worker_contract::{
        ENGINE_ID_LLAMA_CPP, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
    };
    let text_model = |id: &str, purpose, extra| ReportedWorkerModel {
        engine_id: ENGINE_ID_LLAMA_CPP.into(),
        model_id: id.into(),
        install_state: ModelInstallState::Ready,
        capabilities: ModelCapabilityMetadata {
            supported_purposes: vec![purpose],
            extra: Some(extra),
            ..Default::default()
        },
        source: None,
        disk_bytes: 1024,
        last_reported_at: 1000,
    };
    let text_models = [
        text_model(
            "encoder",
            ModelPurposeKind::Embedding,
            serde_json::json!({"space_id":"space-e","dimensions":1024,"pooling":"cls","max_input_tokens":512}),
        ),
        text_model(
            "ranker",
            ModelPurposeKind::Rerank,
            serde_json::json!({"space_id":"space-r","score_kind":"logit","pooling":"rank","max_input_tokens":512}),
        ),
    ];
    storage
        .workers()
        .sync_worker_models(&worker.id, &text_models, 1000)
        .await?;
    for (purpose, model_id, variant, space_id) in [
        (RoutePurpose::Embedding, "rt-embed", "encoder", "space-e"),
        (RoutePurpose::Rerank, "rt-rank", "ranker", "space-r"),
    ] {
        let created = storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: model_id.into(),
                display_name: None,
                purpose: Some(purpose),
                selection_strategy: "traffic_equalization".into(),
                is_enabled: true,
                targets: Some(vec![CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker.id.clone()),
                    worker_engine_id: Some(ENGINE_ID_LLAMA_CPP.into()),
                    model: variant.into(),
                    enabled: true,
                    priority: None,
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: Vec::new(),
                }]),
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        let route = storage.routes().get(&created.model_id).await?.unwrap();
        assert_eq!(route.purpose, Some(purpose));
        assert_eq!(
            storage
                .routes()
                .text_space_id(route.id.as_str())
                .await?
                .as_deref(),
            Some(space_id)
        );
        assert_eq!(route.targets.len(), 1);
        assert_eq!(
            route.targets[0].destination,
            TargetDestination::worker(
                worker.id.clone().into(),
                ENGINE_ID_LLAMA_CPP.into(),
                variant.into(),
            )
        );
    }

    let listed = storage.routes().list().await?;
    assert_eq!(listed.len(), 7);
    verify_route_batch_atomicity(storage, peer, &listed).await?;

    // Worker delete blockers must detect bound worker targets (both enabled and disabled),
    // deduplicated by route `model_id`.
    let blockers = storage
        .workers()
        .find_worker_delete_blockers(&worker.id)
        .await?;
    assert_eq!(blockers.len(), 5);
    let model_blockers = storage
        .workers()
        .find_worker_model_delete_blockers(&worker.id, "audiocpp", "kokoro-82m-disabled")
        .await?;
    assert_eq!(model_blockers.len(), 1);
    assert_eq!(model_blockers[0].id, "rt-tts");
    assert_eq!(model_blockers[0].label, "rt-tts");
    assert!(
        storage
            .workers()
            .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
            .await
            .is_err()
    );

    // Update AudioSpeech route to clear max_queue_wait_ms and verify round-trip.
    let updated = storage
        .routes()
        .put(PutRoute {
            id: Some(
                listed
                    .iter()
                    .find(|r| r.model_id == "rt-tts")
                    .unwrap()
                    .id
                    .clone(),
            ),
            model_id: "rt-tts".into(),
            display_name: None,
            purpose: Some(RoutePurpose::AudioSpeech),
            selection_strategy: "latency_preference".into(),
            is_enabled: true,
            targets: Some(vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("audiocpp".into()),
                model: "kokoro-82m".into(),
                enabled: true,
                priority: Some(5),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: Some(TargetConfigMode::Shared),
                thinking_level_map: Vec::new(),
            }]),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert_eq!(updated.targets.len(), 1);
    assert_eq!(updated.targets[0].max_queue_wait_ms, None);
    assert_eq!(updated.balance, "latency_preference");

    let other = storage.providers().create(cloud("Fallback Cloud")).await?;
    for (id, mut fallback, enabled) in [
        (
            "shared-provider",
            CreateTarget::provider(&other.id, "fallback"),
            true,
        ),
        (
            "disabled-provider",
            CreateTarget::provider(&other.id, "fallback"),
            false,
        ),
        (
            "disabled-worker",
            CreateTarget::worker(&worker.id, "audiocpp", "kokoro-82m"),
            false,
        ),
    ] {
        fallback.enabled = enabled;
        storage
            .routes()
            .put(PutRoute {
                id: None,
                model_id: id.into(),
                display_name: None,
                purpose: Some(RoutePurpose::AudioSpeech),
                selection_strategy: "traffic_equalization".into(),
                is_enabled: true,
                targets: Some(vec![
                    CreateTarget::provider(&provider.id, "primary"),
                    fallback,
                ]),
                default_thinking_level: None,
                billing: None,
            })
            .await?;
    }
    // 同一供应商的多个目标（含停用目标）全部移除；混合路由保留原有 Worker 目标。
    storage.providers().delete(&provider.id).await?;
    assert!(storage.providers().get(&provider.id).await?.is_none());
    assert!(storage.routes().get("rt-inference").await?.is_none());
    assert!(storage.routes().get("rt-search").await?.is_none());
    assert!(storage.routes().get("disabled-provider").await?.is_none());
    assert!(storage.routes().get("disabled-worker").await?.is_none());
    let shared = storage
        .routes()
        .get("shared-provider")
        .await?
        .expect("enabled provider survives");
    assert_eq!(shared.targets.len(), 1);
    assert!(shared.targets[0].enabled);
    assert_eq!(shared.targets[0].provider_id().unwrap().as_str(), other.id);
    storage.providers().delete(&other.id).await?;
    let survivors = storage.routes().list().await?;
    assert_eq!(survivors.len(), 5);
    for route in survivors {
        assert_eq!(
            route.targets.len(),
            if route.model_id == "rt-tts" || route.purpose.is_some_and(|p| p.is_text_retrieval()) {
                1
            } else {
                2
            }
        );
        assert!(
            route
                .targets
                .iter()
                .all(|target| target.worker_id().is_some())
        );
        storage.routes().delete(&route.model_id).await?;
        if route.purpose.is_some_and(|p| p.is_text_retrieval()) {
            assert_eq!(
                storage.routes().text_space_id(route.id.as_str()).await?,
                None
            );
        }
    }
    assert!(
        storage
            .workers()
            .delete_worker(&worker.id, &NoopWorkerDeleteGuard)
            .await?
    );
    Ok(())
}

// 用同一组真实的多态目标验证三库事务。末笔触发唯一性冲突时，之前的新增和更新都不能留下。
async fn verify_route_batch_atomicity(
    storage: &dyn Storage,
    peer: &dyn Storage,
    routes: &[crate::db::models::RouteConfig],
) -> anyhow::Result<()> {
    use super::traits::BindingChanges;
    use crate::db::models::{CreateTarget, PutRoute};
    let original = routes.iter().find(|r| r.model_id == "rt-tts").unwrap();
    let store = storage.routes();
    let mut update = PutRoute {
        id: Some(original.id.clone()),
        model_id: original.model_id.clone(),
        display_name: Some("Updated".into()),
        purpose: original.purpose,
        selection_strategy: original.balance.clone(),
        is_enabled: original.is_enabled,
        targets: Some(
            original
                .targets
                .iter()
                .map(CreateTarget::from_target_config)
                .collect(),
        ),
        default_thinking_level: None,
        billing: None,
    };
    update.targets.as_mut().unwrap()[0].priority = Some(99);
    let create = PutRoute {
        id: None,
        model_id: "new-tts".into(),
        ..update.clone()
    };
    let error = store
        .put_batch(
            vec![update.clone(), create.clone(), create.clone()],
            BindingChanges::default(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Route ID already exists"),
        "{error}"
    );
    assert!(store.get("new-tts").await?.is_none());
    let restored = store.get(&original.model_id).await?.unwrap();
    assert_eq!(
        serde_json::to_value(restored)?,
        serde_json::to_value(original)?
    );
    // 末笔路由已插入后才发现 Worker 不存在，SQL 外键和 Memory 校验必须回滚整批。
    let invalid = PutRoute {
        model_id: "missing-worker-tts".into(),
        targets: Some(vec![CreateTarget::worker(
            "missing-worker",
            "audiocpp",
            "voice",
        )]),
        ..create.clone()
    };
    let provider_id = original
        .targets
        .iter()
        .find_map(|target| target.provider_id())
        .unwrap()
        .as_str();
    let model = crate::provider_models::NewProviderModelRecord {
        provider_id: provider_id.to_owned(),
        model_id: "staged".into(),
        source_kind: crate::provider_models::ProviderModelSourceKind::Manual,
        snapshot_state: crate::provider_models::SnapshotState::Local,
        source_metadata: None,
        metadata_source_provider_id: None,
        presence: crate::provider_models::ProviderModelPresence::Present,
        selection_policy: crate::provider_models::ProviderModelSelectionPolicy::Auto,
        metadata: crate::provider_models::ProviderModelMetadata::bare("staged"),
    };
    let error = store
        .put_batch(
            vec![update.clone(), create.clone(), invalid],
            BindingChanges {
                models: vec![model.clone()],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::Database(db)) => assert!(db.is_foreign_key_violation(), "{error}"),
        _ => assert!(error.to_string().contains("worker not found"), "{error}"),
    }
    assert!(store.get("new-tts").await?.is_none());
    assert!(store.get("missing-worker-tts").await?.is_none());
    assert!(
        storage
            .provider_models()
            .get(provider_id, "staged")
            .await?
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(store.get(&original.model_id).await?.unwrap())?,
        serde_json::to_value(original)?
    );
    store
        .put_batch(
            vec![update.clone(), create],
            BindingChanges {
                models: vec![model.clone()],
                ..Default::default()
            },
        )
        .await?;
    assert!(
        storage
            .provider_models()
            .get(provider_id, "staged")
            .await?
            .is_some()
    );
    let saved = store.get(&original.model_id).await?.unwrap();
    assert_eq!(saved.display_name.as_deref(), Some("Updated"));
    assert_eq!(saved.targets[0].id, original.targets[0].id);
    assert_eq!(saved.targets[0].priority, 99);
    assert!(
        store
            .get("new-tts")
            .await?
            .unwrap()
            .targets
            .iter()
            .any(|t| !t.enabled)
    );
    let mut missing = model.clone();
    missing.provider_id = "missing-provider".into();
    assert!(
        store
            .put_batch(
                vec![],
                BindingChanges {
                    models: vec![missing],
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    assert!(
        storage
            .provider_models()
            .get("missing-provider", "staged")
            .await?
            .is_none()
    );
    for id in ["a/model", "b/model"] {
        let mut row = model.clone();
        row.model_id = id.into();
        storage.provider_models().create(row, None).await?;
    }
    assert_eq!(
        peer.provider_models()
            .find(provider_id, "A/MODEL")
            .await?
            .unwrap()
            .model_id,
        "a/model"
    );
    assert!(
        peer.provider_models()
            .find(provider_id, "model")
            .await?
            .is_none()
    );
    assert!(
        peer.provider_models()
            .find(provider_id, "other/model")
            .await?
            .is_none()
    );
    // 两个独立存储句柄从相同旧快照追加；同时恢复库存，复用生产锁序。
    let source = storage.providers().get(provider_id).await?.unwrap();
    let plan = |name: &str| {
        let mut provider = source.clone();
        provider.id = stravia_runtime_contract::identifier::ProviderId::new().into_string();
        provider.name = name.into();
        let mut route = update.clone();
        let targets = route.targets.as_mut().unwrap();
        let mut target = targets
            .iter()
            .find(|t| t.provider_id == provider_id)
            .unwrap()
            .clone();
        target.provider_id = provider.id.clone();
        target.model = "staged".into();
        targets.clear();
        targets.push(target);
        let mut inventory = model.clone();
        inventory.provider_id = provider.id.clone();
        (
            vec![route],
            BindingChanges {
                models: vec![inventory],
                model_changes: vec![],
                append_to: Some(provider.id.clone()),
                connection: Some((provider, None)),
                publication: None,
            },
        )
    };
    // 在新增清单的最后一笔触发唯一约束，连接、路由和已插入的第一笔必须一起回滚。
    let (failed_routes, mut changes) = plan("Rollback");
    let failed_id = changes.append_to.clone().unwrap();
    changes.models.push(changes.models[0].clone());
    assert!(store.put_batch(failed_routes, changes).await.is_err());
    assert!(storage.providers().get(&failed_id).await?.is_none());
    assert!(
        storage
            .provider_models()
            .get(&failed_id, "staged")
            .await?
            .is_none()
    );
    assert_eq!(
        store.get(&original.model_id).await?.unwrap().targets.len(),
        original.targets.len()
    );
    let (foreign, mut changes) = plan("Missing provider");
    changes.models.clear();
    changes.connection = None;
    assert!(store.put_batch(foreign, changes).await.is_err());
    let (ra, a) = plan("Alias Name");
    let (rb, b) = plan("  alias name  ");
    let (id_a, id_b) = (a.append_to.clone().unwrap(), b.append_to.clone().unwrap());
    let (left, right) = tokio::join!(store.put_batch(ra, a), peer.routes().put_batch(rb, b));
    assert_ne!(left.is_ok(), right.is_ok());
    let (winner, loser) = if left.is_ok() {
        (id_a, id_b)
    } else {
        (id_b, id_a)
    };
    assert!(storage.providers().get(&loser).await?.is_none());
    storage.providers().delete(&winner).await?;
    let (first, a) = plan("Copy A");
    let (second, b) = plan("Copy B");
    let ids = [a.append_to.clone().unwrap(), b.append_to.clone().unwrap()];
    let snapshot = storage
        .provider_models()
        .get(provider_id, "staged")
        .await?
        .unwrap();
    let restore = crate::provider_models::RestoreProviderModel {
        metadata: snapshot.metadata,
        snapshot_state: snapshot.snapshot_state,
        expected_revision: snapshot.revision,
        generated_thinking_level_map: None,
    };
    let (_, _, restored) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::try_join!(
            store.put_batch(first, a),
            peer.routes().put_batch(second, b),
            storage.provider_models().restore(
                provider_id,
                "staged",
                restore,
                &|_, _, _| Ok(()),
                &|| Ok(())
            )
        )
    })
    .await??;
    assert!(matches!(
        restored,
        crate::provider_models::ProviderModelRestore::Applied { .. }
    ));
    let concurrent = store.get(&original.model_id).await?.unwrap();
    assert_eq!(concurrent.targets.len(), original.targets.len() + 2);
    for id in ids {
        assert!(
            concurrent
                .targets
                .iter()
                .any(|target| target.provider_id().is_some_and(|p| p.as_str() == id))
        );
        assert!(
            storage
                .provider_models()
                .get(&id, "staged")
                .await?
                .is_some()
        );
        storage.providers().delete(&id).await?;
    }
    store.delete("new-tts").await?;
    update.display_name = original.display_name.clone();
    update.targets.as_mut().unwrap()[0].priority = Some(original.targets[0].priority);
    store.put(update).await?;
    Ok(())
}

#[tokio::test]
async fn memory_route_worker_engine_and_seven_purposes_roundtrip() -> anyhow::Result<()> {
    let storage = MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
    verify_polymorphic_route_roundtrip(&storage, &storage.clone()).await
}

#[tokio::test]
async fn sqlite_route_worker_engine_and_seven_purposes_roundtrip() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let storage = SqliteStorage::from_pool(pool);
    verify_polymorphic_route_roundtrip(&storage, &SqliteStorage::from_pool(storage.pool().clone()))
        .await
}

#[tokio::test]
async fn postgres_route_worker_engine_and_seven_purposes_roundtrip() -> anyhow::Result<()> {
    let Some(url) = std::env::var("DB_URL")
        .ok()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .or_else(|| std::env::var("STRAVIA_TEST_POSTGRES_URL").ok())
    else {
        return Ok(());
    };
    let isolated = crate::test_support::IsolatedPostgresSchema::connect_latest(
        &url,
        "stravia_worker_routes",
        10,
    )
    .await?;
    let storage = PostgresStorage::from_pool(isolated.pool.clone());
    let result = verify_polymorphic_route_roundtrip(
        &storage,
        &PostgresStorage::from_pool(isolated.pool.clone()),
    )
    .await;
    isolated.close().await?;
    result
}
