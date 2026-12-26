use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use stravia_core::{
    ResourceInUseError, storage::pg18::Pg18DomainStore, test_support::Pg18V2TestDb,
};
use stravia_runtime_contract::db::DbError;
use stravia_worker::{
    CreateWorker, CreateWorkerModelDownloadJob, EngineSpecSourceKind, IssueTransferGrant,
    NoopWorkerDeleteGuard, ReportedWorkerModel, TransitionDownloadJob, UpdateDownloadJobProgress,
    UpdateWorker, UpsertWorkerEngineSpecCache, WorkerDownloadJobStatus as Job,
    WorkerGpuTelemetrySample, WorkerTelemetryBucketRecord, WorkerTelemetrySample,
};
use stravia_worker_contract::{DeploymentMode, ModelInstallState, WorkerAdminState as State};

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
    let (a, b) = tokio::join!(
        store.transition_worker_state(id, State::Pending, State::Active),
        store.transition_worker_state(id, State::Pending, State::Disabled)
    );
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
    let (a, b) = tokio::join!(
        w.update_worker(
            id,
            UpdateWorker {
                name: Some("updated".into()),
                ..Default::default()
            }
        ),
        w.update_worker(
            id,
            UpdateWorker {
                notes: Some("notes".into()),
                ..Default::default()
            }
        )
    );
    a?.context("patch name")?;
    b?.context("patch notes")?;
    let row = w.get_worker(id).await?.context("missing worker")?;
    assert_eq!(
        (row.name.as_str(), row.notes.as_str(), row.admin_state),
        ("updated", "notes", new)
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
    let id = &w.create_worker(input("worker")).await?.id;
    let token = w.issue_enrollment_token(id, 100, 1000).await?;
    let raw = token.token.expose_secret();
    assert!(!format!("{:?}", token.token).contains(raw));
    let (a, b) = tokio::join!(
        w.consume_enrollment_token(raw, 1001),
        w.consume_enrollment_token(raw, 1001)
    );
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
    assert_eq!(w.sweep_expired_enrollment_tokens(1004, 1001, 10).await?, 2);
    let other = w.create_worker(input("other")).await?.id;
    let second = w.issue_enrollment_token(&other, 100, 1005).await?;
    w.consume_enrollment_token(second.token.expose_secret(), 1006)
        .await?
        .context("second enrollment")?;
    let (forward, reverse) = tokio::join!(
        w.switch_remote_worker(id, &other),
        w.switch_remote_worker(&other, id)
    );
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
    let (a, b) = tokio::join!(
        w.consume_upload_transfer_grant(hash, id, "first", None, 1002),
        w.consume_upload_transfer_grant(hash, id, "second", None, 1002)
    );
    assert_ne!(a?.is_some(), b?.is_some());
    assert_eq!(
        w.sweep_expired_transfer_grants(1100, 1002, 10)
            .await?
            .deleted_count,
        1
    );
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

#[tokio::test]
#[ignore = "requires PG 18"]
async fn inventory_download_retry_and_completion() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let w = store.workers();
    let id = w.create_worker(input("worker")).await?.id;
    let reported = ReportedWorkerModel {
        engine_id: "engine".into(),
        model_id: "model".into(),
        install_state: ModelInstallState::Ready,
        capabilities: Default::default(),
        source: None,
        disk_bytes: 120,
        last_reported_at: 999,
    };
    assert_eq!(
        w.sync_worker_models(&id, &[reported], 1000).await?[0].last_reported_at,
        999
    );
    assert_eq!(
        w.sync_worker_models(&id, &[], 1001).await?[0].install_state,
        ModelInstallState::Unavailable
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
    assert_eq!(w.get_latest_engine_spec_cache("engine").await?, Some(spec));
    let license = w
        .record_model_license_acceptance("model", "license", "owner", 1234)
        .await?;
    assert_eq!(
        w.get_model_license_acceptance("model", "license").await?,
        Some(license)
    );
    let job = CreateWorkerModelDownloadJob {
        worker_id: id.clone(),
        engine_id: "engine".into(),
        worker_model_id: "model".into(),
        request_spec_json: json!({}),
        total_bytes: 200,
        selected_mirror: None,
    };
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
    w.transition_download_job(j, transition(Job::Running, Job::Failed), 1003)
        .await?
        .context("fail")?;
    let (a, b) = tokio::join!(
        w.transition_download_job(j, transition(Job::Failed, Job::Running), 1004),
        w.transition_download_job(j, transition(Job::Failed, Job::Running), 1004)
    );
    assert_ne!(a?.is_some(), b?.is_some());
    let complete = w
        .transition_download_job(j, transition(Job::Running, Job::Completed), 1005)
        .await?
        .context("complete")?;
    assert_eq!(
        (complete.retry_count, complete.finished_at),
        (1, Some(1005))
    );
    assert_eq!(w.sweep_terminal_download_jobs(1005, 1).await?, 1);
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
    let missing = store
        .register_worker_route("absent", "a")
        .await
        .err()
        .context("missing FK")?;
    assert!(
        matches!(missing.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="worker_replica_routes_worker_id_fkey")
    );
    let route = store
        .register_worker_route(&id, "a")
        .await?
        .context("route a")?;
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
    p.close().await;
    db.cleanup().await
}
