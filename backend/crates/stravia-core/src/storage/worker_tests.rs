use std::sync::Arc;

use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

use super::traits::{
    Storage, verify_audio_transcript_derivative_storage_contract, verify_worker_storage_contract,
};
use super::{MemoryStorage, PostgresStorage, SqliteStorage};
use crate::error::ResourceInUseError;
use crate::storage::memory_workers::MemoryWorkerRouteBinding;
use crate::worker::{CreateWorker, NoopWorkerDeleteGuard};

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
            backend_id: "backend-1".to_owned(),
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
    assert_eq!(in_use.blockers[0].id, "backend-1");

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
    assert_eq!(in_use.blockers[0].id, "mb-1");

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
        assert_eq!(in_use.blockers[0].id, "mb-1");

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
