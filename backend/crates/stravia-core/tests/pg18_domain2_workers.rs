use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use stravia_core::db::models::{CreateTarget, PutRoute, RoutePurpose};
use stravia_core::{
    ResourceInUseError, storage::pg18::Pg18DomainStore, test_support::Pg18V2TestDb,
};
use stravia_runtime_contract::db::DbError;
use stravia_worker::DownloadTransferSource;
use stravia_worker::{
    CreateWorker, CreateWorkerModelDownloadJob, EngineSpecSourceKind, IssueTransferGrant,
    NoopWorkerDeleteGuard, ReportedWorkerModel, TransitionDownloadJob, UpdateDownloadJobProgress,
    UpdateWorker, UpsertWorkerEngineSpecCache, WorkerDownloadJobStatus as Job,
    WorkerGpuTelemetrySample, WorkerTelemetryBucketRecord, WorkerTelemetrySample,
};
use stravia_worker_contract::{
    DeploymentMode, ENGINE_ID_LLAMA_CPP, ModelInstallState, WorkerAdminState as State,
};
use tokio::sync::Barrier;

async fn race<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let barrier = Barrier::new(2);
    tokio::join!(
        async {
            barrier.wait().await;
            a.await
        },
        async {
            barrier.wait().await;
            b.await
        }
    )
}

const LOCK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

#[tokio::test]
#[ignore = "requires PG 18"]
async fn shared_worker_storage_contract() -> Result<()> {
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
    stravia_core::storage::traits::verify_worker_storage_contract(
        std::sync::Arc::new(Pg18DomainStore::new(db.pool().clone())),
        Some("dl-art"),
    )
    .await?;
    db.cleanup().await
}

fn input(name: &str) -> CreateWorker {
    CreateWorker {
        deployment_mode: DeploymentMode::Remote,
        name: name.into(),
        notes: String::new(),
        tags: vec![],
        admin_state: State::Pending,
        node_policy: Default::default(),
        cost_config_json: Some(json!(null)),
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn worker_patches_state_cas_and_reference_guards() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let worker = w.create_worker(input(" node ")).await?;
    let id = &worker.id;
    assert_eq!(worker.name, "node");
    assert_eq!(worker.cost_config_json, None);
    let (a, b) = race(
        store.transition_worker_state(id, State::Pending, State::Active),
        store.transition_worker_state(id, State::Pending, State::Disabled),
    )
    .await;
    let (a, b) = (a?, b?);
    assert_ne!(a.is_some(), b.is_some());
    let (old, new) = a.or(b).context("missing change")?;
    assert_eq!(old, State::Pending);
    assert_eq!(
        new,
        if a.is_some() {
            State::Active
        } else {
            State::Disabled
        }
    );
    let (a, b) = race(
        w.update_worker(
            id,
            UpdateWorker {
                name: Some("updated".into()),
                ..Default::default()
            },
        ),
        w.update_worker(
            id,
            UpdateWorker {
                notes: Some("notes".into()),
                ..Default::default()
            },
        ),
    )
    .await;
    a?.context("patch name")?;
    b?.context("patch notes")?;
    let row = w.get_worker(id).await?.context("missing worker")?;
    assert_eq!(
        (row.name.as_str(), row.notes.as_str(), row.admin_state),
        ("updated", "notes", new)
    );
    assert!(row.updated_at >= row.created_at);
    let invalid = w
        .update_worker_snapshots(id, None, None, Some(-210_866_803_200_001))
        .await
        .expect_err("before Julian day zero");
    assert_eq!(
        invalid.to_string(),
        "worker timestamp before PostgreSQL epoch limit"
    );
    assert_eq!(w.list_workers(Default::default()).await?, vec![row]);
    let mut sidecar = input("singleton");
    sidecar.deployment_mode = DeploymentMode::ManagedSidecar;
    w.create_worker(sidecar.clone()).await?;
    let duplicate = w
        .create_worker(sidecar)
        .await
        .err()
        .context("duplicate sidecar")?;
    assert!(
        matches!(duplicate.downcast_ref::<DbError>(),Some(DbError::UniqueViolation{constraint:Some(c),..}) if c=="idx_workers_singleton_sidecar")
    );
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO models(id,model_id) VALUES('model','route')")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO model_backends(id,model_id,backend_kind,worker_id,worker_engine_id,model) VALUES('backend','model','worker',$1,'engine','model')").bind(id).execute(pool).await?;
    assert_eq!(w.find_worker_delete_blockers(id).await?.len(), 1);
    assert_eq!(
        w.find_worker_model_delete_blockers(id, "engine", "model")
            .await?
            .len(),
        1
    );
    let blocked = w
        .delete_worker(id, &NoopWorkerDeleteGuard)
        .await
        .err()
        .context("deleted referenced worker")?;
    assert!(blocked.is::<ResourceInUseError>());
    let restrict = sqlx::query("DELETE FROM workers WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await
        .err()
        .context("missing restrict")?;
    assert_eq!(
        restrict
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("23001")
    );
    assert!(matches!(
        stravia_db::map_sqlx_error(restrict),
        DbError::ForeignKeyViolation { .. }
    ));
    sqlx::query("DELETE FROM models WHERE id='model'")
        .execute(pool)
        .await?;
    // 模拟未知扩展引用，分别触发 RESTRICT (23001) 和 NO ACTION (23503)。
    sqlx::query("CREATE TABLE extra_refs (restricted text REFERENCES workers(id) ON DELETE RESTRICT, ordinary text REFERENCES workers(id))").execute(pool).await?;
    for (restricted, ordinary) in [(Some(id), None), (None, Some(id))] {
        sqlx::query("INSERT INTO extra_refs VALUES ($1,$2)")
            .bind(restricted)
            .bind(ordinary)
            .execute(pool)
            .await?;
        let err = w
            .delete_worker(id, &NoopWorkerDeleteGuard)
            .await
            .expect_err("extension reference");
        let conflict = err.downcast::<ResourceInUseError>()?;
        assert_eq!(conflict.blockers[0].label, "worker_reference");
        assert_eq!(conflict.blockers[0].id, *id);
        sqlx::query("DELETE FROM extra_refs").execute(pool).await?;
    }
    assert!(w.delete_worker(id, &NoopWorkerDeleteGuard).await?);
    assert!(!w.delete_worker(id, &NoopWorkerDeleteGuard).await?);
    assert!(
        store
            .transition_worker_state(id, new, State::Revoked)
            .await?
            .is_none()
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn single_enrollment_rotation_and_transfer_consumption() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    for _ in 0..8 {
        let id = &w.create_worker(input("worker")).await?.id;
        let token = w.issue_enrollment_token(id, 100, 1000).await?;
        assert!(
            w.enrollment_targets()
                .await?
                .iter()
                .any(|(worker, hash)| worker == id && hash == &token.record.token_hash)
        );
        let raw = token.token.expose_secret();
        assert!(!format!("{:?}", token.token).contains(raw));
        let (a, b) = race(
            w.consume_enrollment_token(raw, 1001),
            w.consume_enrollment_token(raw, 1001),
        )
        .await;
        let (a, b) = (a?, b?);
        assert_ne!(a.is_some(), b.is_some());
        let result = a.or(b).context("enrollment failed")?;
        assert_eq!(result.worker.admin_state, State::Active);
        let credential = result.credential;
        let secret = credential.credential.expose_secret();
        let debug = format!("{credential:?}");
        assert!(!debug.contains(secret) && !debug.contains(&credential.record.secret_hash));
        assert!(
            serde_json::to_value(&credential.record)?
                .get("secret_hash")
                .is_none()
        );
        assert_eq!(w.list_worker_credentials(id).await?.len(), 1);
        assert_eq!(
            w.list_enrollment_tokens(id).await?[0].consumed_at,
            Some(1001)
        );
        assert!(
            !w.revoke_enrollment_token(&token.record.token_hash, 1002)
                .await?
        );
        let expired = w.issue_enrollment_token(id, 1, 1001).await?;
        assert!(
            w.consume_enrollment_token(expired.token.expose_secret(), 1002)
                .await?
                .is_none()
        );
        assert_eq!(w.revoke_all_enrollment_tokens(id, 1002).await?, 1);
        let mut snapshots = db.pool().primary().begin().await?;
        sqlx::query("UPDATE workers SET last_seen_at=now() WHERE id=$1")
            .bind(id)
            .execute(&mut *snapshots)
            .await?;
        let read = tokio::time::timeout(
            LOCK_DEADLINE,
            w.verify_worker_credential(secret, 1002, false),
        )
        .await??
        .context("read while snapshot writes")?;
        assert_eq!(read.credential.created_at, 1001);
        assert_eq!(read.worker.created_at, result.worker.created_at);
        let touched = tokio::time::timeout(
            LOCK_DEADLINE,
            w.verify_worker_credential(secret, 1002, true),
        )
        .await??
        .context("touch while snapshot writes")?;
        assert_eq!(touched.credential.last_used_at, Some(1002));
        sqlx::query("SELECT key_id FROM worker_credentials WHERE worker_id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *snapshots)
            .await?;
        for touch in [false, true] {
            let verified = tokio::time::timeout(
                LOCK_DEADLINE,
                w.verify_worker_credential(secret, 1002, touch),
            )
            .await??
            .context("verification should not need a credential lock")?;
            assert_eq!(verified.credential.last_used_at, Some(1002));
        }
        snapshots.rollback().await?;
        let next = w.rotate_worker_credential(id, 100, 1002).await?;
        assert!(
            w.verify_worker_credential(secret, 1003, true)
                .await?
                .is_some()
        );
        assert!(
            w.confirm_worker_credential_rotation(id, &next.record.key_id)
                .await?
        );
        assert!(
            w.verify_worker_credential(secret, 1004, false)
                .await?
                .is_none()
        );
        assert!(
            w.verify_worker_credential(next.credential.expose_secret(), 1004, true)
                .await?
                .is_some()
        );
        let active = next.credential.expose_secret();
        let inside = w
            .verify_worker_credential(active, 2003, true)
            .await?
            .context("throttled")?;
        assert_eq!(inside.credential.last_used_at, Some(1004));
        let (a, b) = race(
            w.verify_worker_credential(active, 2004, true),
            w.verify_worker_credential(active, 2004, true),
        )
        .await;
        for result in [a?, b?] {
            assert_eq!(
                result
                    .context("concurrent refresh")?
                    .credential
                    .last_used_at,
                Some(2004)
            );
        }
        assert_eq!(w.sweep_expired_enrollment_tokens(1004, 1001, 10).await?, 2);
        let other = w.create_worker(input("other")).await?.id;
        let second = w.issue_enrollment_token(&other, 100, 1005).await?;
        w.consume_enrollment_token(second.token.expose_secret(), 1006)
            .await?
            .context("second enrollment")?;
        let (forward, reverse) = race(
            w.switch_remote_worker(id, &other),
            w.switch_remote_worker(&other, id),
        )
        .await;
        forward?.context("forward switch")?;
        reverse?.context("reverse switch")?;
        let nodes = w.list_workers(Default::default()).await?;
        for state in [State::Active, State::Disabled] {
            assert_eq!(
                nodes
                    .iter()
                    .filter(|node| node.admin_state == state)
                    .count(),
                1
            );
        }
        let grant = w
            .issue_transfer_grant(
                IssueTransferGrant::Upload {
                    worker_id: id.clone(),
                    task_id: "job".into(),
                    principal: "user".into(),
                    max_bytes: 100,
                    allowed_mime_prefixes: vec!["audio/".into()],
                    ttl_ms: 100,
                },
                1000,
            )
            .await?;
        let hash = &grant.record.token_hash;
        let (a, b) = race(
            w.consume_upload_transfer_grant(hash, id, "first", None, 1002),
            w.consume_upload_transfer_grant(hash, id, "second", None, 1002),
        )
        .await;
        assert_ne!(a?.is_some(), b?.is_some());
        assert_eq!(
            w.sweep_expired_transfer_grants(1100, 1002, 10)
                .await?
                .deleted_count,
            1
        );
        let download = w
            .issue_transfer_grant(
                IssueTransferGrant::Download {
                    worker_id: id.clone(),
                    task_id: "download".into(),
                    principal: None,
                    source: DownloadTransferSource::EphemeralFile {
                        ephemeral_key: "audio.wav".into(),
                    },
                    ttl_ms: 100,
                },
                1000,
            )
            .await?;
        let hash = &download.record.token_hash;
        let (first, second) = race(
            w.mark_download_transfer_grant_consumed(hash, id, 1002),
            w.mark_download_transfer_grant_consumed(hash, id, 1002),
        )
        .await;
        assert_ne!(first?.is_some(), second?.is_some());
        assert_eq!(
            w.sweep_expired_transfer_grants(i64::MAX, i64::MIN, 10)
                .await?
                .deleted_count,
            1
        );
        assert_eq!(
            w.sweep_expired_worker_credentials(i64::MAX, i64::MAX, 10)
                .await?,
            1
        );
        assert_eq!(
            w.sweep_expired_enrollment_tokens(i64::MIN, i64::MAX, 10)
                .await?,
            1
        );
        assert!(w.delete_worker(id, &NoopWorkerDeleteGuard).await?);
        assert!(w.delete_worker(&other, &NoopWorkerDeleteGuard).await?);
    }
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn switch_does_not_block_reverse_route_foreign_keys() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let mut ids = [
        w.create_worker(input("first")).await?.id,
        w.create_worker(input("second")).await?.id,
    ];
    ids.sort();
    let [low, high] = &ids;
    for id in &ids {
        let token = w.issue_enrollment_token(id, 100, 1000).await?;
        w.consume_enrollment_token(token.token.expose_secret(), 1001)
            .await?
            .context("enroll")?;
    }
    // 将反序绑定停在两个 INSERT 之间。切换必须在第二个外键校验前完成，不能等待第一个 KEY SHARE。
    let mut tx = db.pool().primary().begin().await?;
    sqlx::query("INSERT INTO models(id,model_id) VALUES ('pair','pair')")
        .execute(&mut *tx)
        .await?;
    let insert = "INSERT INTO model_backends(id,model_id,backend_kind,worker_id,worker_engine_id,model) VALUES ($1,'pair','worker',$1,'engine','model')";
    sqlx::query(insert).bind(high).execute(&mut *tx).await?;
    let barrier = Barrier::new(2);
    let bind = async {
        barrier.wait().await;
        barrier.wait().await;
        sqlx::query(insert).bind(low).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let switch = async {
        barrier.wait().await;
        w.switch_remote_worker(low, high)
            .await?
            .context("switch with high FK held")?;
        barrier.wait().await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(LOCK_DEADLINE, async { tokio::try_join!(bind, switch) }).await??;
    for round in 0..8 {
        let (from, to) = if round % 2 == 0 {
            (high, low)
        } else {
            (low, high)
        };
        let route = PutRoute {
            purpose: Some(RoutePurpose::Inference),
            id: None,
            model_id: format!("route-{round}").into(),
            display_name: None,
            selection_strategy: "traffic_equalization".into(),
            is_enabled: true,
            targets: Some(vec![
                CreateTarget::worker(high, ENGINE_ID_LLAMA_CPP, "model"),
                CreateTarget::worker(low, ENGINE_ID_LLAMA_CPP, "model"),
            ]),
            default_thinking_level: None,
            billing: None,
        };
        let (switched, bound) =
            race(w.switch_remote_worker(from, to), store.routes().put(route)).await;
        switched?.context("switch")?;
        assert_eq!(bound?.targets.len(), 2);
    }
    db.cleanup().await
}

fn transition(from: Job, to: Job) -> TransitionDownloadJob {
    TransitionDownloadJob {
        expected_statuses: vec![from],
        next_status: to,
        stage: None,
        downloaded_bytes: None,
        total_bytes: None,
        selected_mirror: None,
        increment_retry_count: from == Job::Failed,
        error_code: None,
        error_message: None,
    }
}

fn download_job(id: &str, model: &str) -> CreateWorkerModelDownloadJob {
    CreateWorkerModelDownloadJob {
        worker_id: id.into(),
        engine_id: "engine".into(),
        worker_model_id: model.into(),
        request_spec_json: json!({}),
        total_bytes: 200,
        selected_mirror: None,
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn concurrent_enqueue_and_failed_retry_share_one_slot() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let id = w.create_worker(input("worker")).await?.id;
    for round in 0..8 {
        let job = download_job(&id, &format!("model-{round}"));
        let created = match race(
            w.create_download_job(job.clone(), 1000),
            w.create_download_job(job.clone(), 1000),
        )
        .await
        {
            (Ok(record), Err(conflict)) | (Err(conflict), Ok(record))
                if conflict.is::<ResourceInUseError>() =>
            {
                record
            }
            other => anyhow::bail!("expected one active download: {other:?}"),
        };
        w.transition_download_job(&created.id, transition(Job::Queued, Job::Failed), 1001)
            .await?
            .context("fail")?;
        match race(
            w.create_download_job(job, 1002),
            w.transition_download_job(&created.id, transition(Job::Failed, Job::Running), 1002),
        )
        .await
        {
            (Ok(queued), Err(conflict)) if conflict.is::<ResourceInUseError>() => {
                assert_eq!(queued.status, Job::Queued)
            }
            (Err(conflict), Ok(Some(retried))) if conflict.is::<ResourceInUseError>() => {
                assert_eq!(retried.status, Job::Running)
            }
            other => anyhow::bail!("expected enqueue or retry to own the slot: {other:?}"),
        }
        assert_eq!(
            w.list_download_jobs(Some(&id), Some(&[Job::Queued, Job::Running]))
                .await?
                .len(),
            round + 1
        );
    }
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn worker_delete_cascades_to_every_child() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let pool = db.pool().primary();
    let id = w.create_worker(input("worker")).await?.id;
    let token = w.issue_enrollment_token(&id, 100, 1000).await?;
    w.consume_enrollment_token(token.token.expose_secret(), 1001)
        .await?
        .context("enroll")?;
    w.create_download_job(download_job(&id, "model"), 1002)
        .await?;
    w.sync_worker_models(&id, &[reported_model()], 1002).await?;
    w.issue_transfer_grant(
        IssueTransferGrant::Download {
            worker_id: id.clone(),
            task_id: "job".into(),
            principal: None,
            source: DownloadTransferSource::EphemeralFile {
                ephemeral_key: "source.wav".into(),
            },
            ttl_ms: 100,
        },
        1002,
    )
    .await?;
    sqlx::query("INSERT INTO replica_leases(replica_id,role,internal_addr,expires_at) VALUES ('hub','worker_hub','addr',now()+interval '1 hour')").execute(pool).await?;
    store
        .register_worker_route(&id, "hub")
        .await?
        .context("route")?;
    w.upsert_worker_telemetry_bucket(&sample(&id, Utc::now().timestamp_millis(), None))
        .await?;
    let counts = "SELECT ARRAY[(SELECT count(*) FROM worker_credentials),
        (SELECT count(*) FROM worker_enrollment_tokens), (SELECT count(*) FROM worker_models),
        (SELECT count(*) FROM worker_model_download_jobs), (SELECT count(*) FROM worker_replica_routes),
        (SELECT count(*) FROM worker_transfer_grants), (SELECT count(*) FROM worker_telemetry_buckets),
        (SELECT count(*) FROM worker_telemetry_gpu_buckets)]";
    assert_eq!(
        sqlx::query_scalar::<_, Vec<i64>>(counts)
            .fetch_one(pool)
            .await?,
        vec![1; 8]
    );
    assert!(w.delete_worker(&id, &NoopWorkerDeleteGuard).await?);
    assert_eq!(
        sqlx::query_scalar::<_, Vec<i64>>(counts)
            .fetch_one(pool)
            .await?,
        vec![0; 8]
    );
    db.cleanup().await
}

fn reported_model() -> ReportedWorkerModel {
    ReportedWorkerModel {
        engine_id: "engine".into(),
        model_id: "model".into(),
        install_state: ModelInstallState::Ready,
        capabilities: Default::default(),
        source: None,
        disk_bytes: 120,
        last_reported_at: 999,
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn inventory_download_retry_and_completion() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let id = w.create_worker(input("worker")).await?.id;
    let reported = reported_model();
    assert_eq!(
        w.sync_worker_models(&id, &[reported], 1000).await?[0].last_reported_at,
        999
    );
    assert_eq!(
        w.sync_worker_models(&id, &[], 1001).await?[0].install_state,
        ModelInstallState::Unavailable
    );
    let model = w
        .get_worker_model(&id, "engine", "model")
        .await?
        .context("missing model")?;
    assert_eq!(
        w.list_worker_models(Some(&id), Some("engine")).await?,
        vec![model]
    );
    let spec = w
        .upsert_engine_spec_cache(UpsertWorkerEngineSpecCache {
            engine_id: "engine".into(),
            engine_tag: "v1".into(),
            specs_json: json!({}),
            licenses_json: json!([]),
            etag: None,
            source_kind: EngineSpecSourceKind::LocalImport,
            fetched_at: 1234,
        })
        .await?;
    assert_eq!(
        w.get_engine_spec_cache("engine", "v1").await?,
        Some(spec.clone())
    );
    assert_eq!(w.get_latest_engine_spec_cache("engine").await?, Some(spec));
    let license = w
        .record_model_license_acceptance("model", "license", "owner", 1234)
        .await?;
    assert_eq!(
        w.get_model_license_acceptance("model", "license").await?,
        Some(license)
    );
    let job = download_job(&id, "model");
    let created = w.create_download_job(job.clone(), 1000).await?;
    assert_eq!(created.status, Job::Queued);
    let conflict = w
        .create_download_job(job, 1001)
        .await
        .err()
        .context("duplicate accepted")?;
    assert!(conflict.is::<ResourceInUseError>());
    let j = &created.id;
    w.transition_download_job(j, transition(Job::Queued, Job::Running), 1001)
        .await?
        .context("start")?;
    w.update_download_job_progress(
        j,
        UpdateDownloadJobProgress {
            downloaded_bytes: 50,
            ..Default::default()
        },
        1002,
    )
    .await?
    .context("progress")?;
    let progress: i32 =
        sqlx::query_scalar("SELECT progress_permille FROM worker_model_download_jobs WHERE id=$1")
            .bind(j)
            .fetch_one(db.pool().primary())
            .await?;
    assert_eq!(progress, 250);
    let huge = i64::MAX as u64;
    let record = w
        .update_download_job_progress(
            j,
            UpdateDownloadJobProgress {
                downloaded_bytes: huge,
                total_bytes: Some(huge),
                ..Default::default()
            },
            1003,
        )
        .await?
        .context("large progress")?;
    assert_eq!(record.downloaded_bytes, huge);
    assert_eq!(w.get_download_job(j).await?, Some(record.clone()));
    assert_eq!(
        w.list_download_jobs(Some(&id), Some(&[Job::Running]))
            .await?,
        vec![record]
    );
    w.transition_download_job(j, transition(Job::Running, Job::Failed), 1003)
        .await?
        .context("fail")?;
    let (a, b) = race(
        w.transition_download_job(j, transition(Job::Failed, Job::Running), 1004),
        w.transition_download_job(j, transition(Job::Failed, Job::Running), 1004),
    )
    .await;
    assert_ne!(a?.is_some(), b?.is_some());
    let complete = w
        .transition_download_job(j, transition(Job::Running, Job::Completed), 1005)
        .await?
        .context("complete")?;
    assert_eq!(
        (complete.retry_count, complete.finished_at),
        (1, Some(1005))
    );
    assert_eq!(w.sweep_terminal_download_jobs(i64::MIN, 1).await?, 0);
    assert_eq!(w.sweep_terminal_download_jobs(i64::MAX, 1).await?, 1);
    assert!(w.get_download_job(j).await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn replica_handoff_lease_expiry_and_route_cleanup() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let id = store.workers().create_worker(input("worker")).await?.id;
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO replica_leases(replica_id,role,internal_addr,expires_at) VALUES ('a','worker_hub','addr-a',now()+interval '1 hour'),('b','worker_hub','addr-b',now()+interval '1 hour')").execute(pool).await?;
    sqlx::query("INSERT INTO replica_leases(replica_id,role,internal_addr,expires_at) VALUES ('blank','worker_hub','   ',now()+interval '1 hour')").execute(pool).await?;
    assert!(store.register_worker_route(&id, "blank").await?.is_none());
    let missing = store
        .register_worker_route("absent", "a")
        .await
        .err()
        .context("missing FK")?;
    assert!(
        matches!(missing.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="worker_replica_routes_worker_id_fkey")
    );
    let mut heartbeat = pool.begin().await?;
    sqlx::query(
        "UPDATE replica_leases SET expires_at=now()+interval '2 hours' WHERE replica_id='a'",
    )
    .execute(&mut *heartbeat)
    .await?;
    let route = tokio::time::timeout(LOCK_DEADLINE, store.register_worker_route(&id, "a"))
        .await??
        .context("route a")?;
    heartbeat.rollback().await?;
    assert_eq!(route.internal_addr, "addr-a");
    store
        .register_worker_route(&id, "b")
        .await?
        .context("route b")?;
    assert!(!store.heartbeat_worker_route(&id, "a").await?);
    assert!(store.heartbeat_worker_route(&id, "b").await?);
    let current = store
        .worker_route(&id, route.updated_at)
        .await?
        .context("route missing")?;
    assert_eq!(current.replica_id, "b");
    let cutoff = current.updated_at + Duration::seconds(1);
    assert!(store.worker_route(&id, cutoff).await?.is_none());
    assert_eq!(store.sweep_worker_routes(cutoff).await?, 1);
    store
        .register_worker_route(&id, "a")
        .await?
        .context("reconnect")?;
    sqlx::query("UPDATE replica_leases SET expires_at=now() WHERE replica_id='a'")
        .execute(pool)
        .await?;
    assert!(store.worker_route(&id, route.updated_at).await?.is_none());
    assert!(!store.heartbeat_worker_route(&id, "a").await?);
    assert!(store.register_worker_route(&id, "a").await?.is_none());
    sqlx::query("DELETE FROM replica_leases WHERE replica_id='a'")
        .execute(pool)
        .await?;
    assert_eq!(
        store
            .sweep_worker_routes(cutoff + Duration::hours(1))
            .await?,
        0
    );
    db.cleanup().await
}

fn sample(id: &str, at: i64, usage: Option<f64>) -> WorkerTelemetryBucketRecord {
    WorkerTelemetryBucketRecord::from_sample(
        id.into(),
        &WorkerTelemetrySample {
            timestamp_ms: at,
            vram_total_bytes: Some(100),
            vram_used_bytes: Some(35),
            gpu_utilization_percent: usage,
            gpu_temperature_celsius: Some(39.5),
            ram_total_bytes: Some(100),
            ram_used_bytes: Some(50),
            cpu_utilization_percent: None,
            disk_total_bytes: Some(300),
            disk_available_bytes: Some(210),
            slots_total: 4,
            slots_used: 3,
            active_tasks: 2,
            queued_tasks: 1,
            active_downloads: 1,
            gpu_devices: vec![WorkerGpuTelemetrySample {
                device_id: "gpu0".into(),
                vram_total_bytes: Some(100),
                vram_used_bytes: Some(35),
                gpu_utilization_percent: usage,
                gpu_temperature_celsius: Some(39.5),
            }],
        },
    )
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn monthly_telemetry_under_shanghai_session_matches_worker_aggregation() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool =
        stravia_db::DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?;
    let p = pool.primary();
    sqlx::query("SET TIME ZONE 'Asia/Shanghai'")
        .execute(p)
        .await?;
    sqlx::query("SET synchronous_commit = on")
        .execute(p)
        .await?;
    let boundary: DateTime<Utc> = sqlx::query_scalar(
        "SELECT (date_trunc('month',now() AT TIME ZONE 'UTC') + interval '1 month') AT TIME ZONE 'UTC'",
    ).fetch_one(p).await?;
    let next = boundary.timestamp_millis();
    let first = next - 60_000;
    let store = Pg18DomainStore::new(pool.clone());
    let w = store.workers();
    let id = &w.create_worker(input("worker")).await?.id;
    let missing = w
        .upsert_worker_telemetry_bucket(&sample(id, 0, None))
        .await
        .expect_err("missing monthly partition");
    assert!(matches!(
        missing.downcast_ref::<DbError>(),
        Some(DbError::CheckViolation {
            constraint: None,
            ..
        })
    ));
    let mut before = sample(id, first + 1, None);
    let second = sample(id, first + 1002, Some(42.0));
    let third = sample(id, first + 2000, Some(10.0));
    let after = sample(id, next + 7, Some(30.0));
    for bucket in [&before, &second, &third, &after] {
        w.upsert_worker_telemetry_bucket(bucket).await?;
    }
    before.merge_from(&second);
    before.merge_from(&third);
    assert_eq!(
        w.list_worker_telemetry_buckets(id, first, next).await?,
        vec![before, after.clone()]
    );
    assert_eq!(
        w.list_worker_telemetry_buckets(id, i64::MIN, i64::MAX)
            .await?
            .len(),
        2
    );
    assert_eq!(w.sweep_worker_telemetry_buckets(i64::MIN, 10).await?, 0);
    let partitions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(DISTINCT tableoid) FROM worker_telemetry_buckets), \
                (SELECT count(DISTINCT tableoid) FROM worker_telemetry_gpu_buckets)",
    )
    .fetch_one(p)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW synchronous_commit")
            .fetch_one(p)
            .await?,
        "on"
    );
    assert_eq!(partitions, (2, 2));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW TIME ZONE")
            .fetch_one(p)
            .await?,
        "Asia/Shanghai"
    );
    assert_eq!(w.sweep_worker_telemetry_buckets(next, 10).await?, 1);
    assert_eq!(
        w.list_worker_telemetry_buckets(id, first, next).await?,
        vec![after]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM worker_telemetry_gpu_buckets")
            .fetch_one(p)
            .await?,
        1
    );
    assert_eq!(w.sweep_worker_telemetry_buckets(i64::MAX, 10).await?, 1);
    p.close().await;
    db.cleanup().await
}
