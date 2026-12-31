use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use std::{sync::Arc, time::Duration};
use stravia_core::storage::{
    cli_grants::CliGrant,
    pg18::{
        Pg18DomainStore,
        ephemeral_auth_flows::{DevicePoll, FlowError, FlowKind, NewFlow, StepUpBinding},
        routing_availability::{
            AVAILABILITY_CHANNEL, RoutingAvailability, RoutingAvailabilityIndex,
            publish_availability_changed,
        },
        rpm_window_counters::RpmSubject,
    },
};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_db::{DbPool, ListenStatus, PgNotifyHub, PgNotifySignal};
use stravia_runtime_contract::{
    db::{DbError, ExtensionTx},
    domain_view::ViewError,
    principal::PrincipalScope,
    provider_availability::{
        AllowanceEvent, AllowanceEventHook, AllowanceEventKind, CeProviderAvailabilityView,
        NoopAllowanceEventHook,
    },
};
use tokio::{
    sync::Barrier,
    task::JoinSet,
    time::{Instant, timeout},
};
use uuid::Uuid;

async fn refreshed(
    view: &RoutingAvailability,
    previous: &Arc<RoutingAvailabilityIndex>,
) -> Result<()> {
    timeout(Duration::from_millis(500), async {
        while Arc::ptr_eq(previous, &view.snapshot()) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

fn binding() -> StepUpBinding {
    StepUpBinding {
        user_id: "user".into(),
        grant_id: "grant".into(),
        operation_id: "operation".into(),
        target_key: "target".into(),
        project_id: "project".into(),
        canonical_body_hash: "body".into(),
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn step_up_cas_replay_expiration_and_cleanup() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let secret = Uuid::new_v4().to_string();
    let b = binding();
    assert!(matches!(
        " ".parse::<FlowKind>(),
        Err(FlowError::InvalidKind)
    ));
    for ttl in [-1, 0, 301] {
        assert!(matches!(
            store
                .start_auth_flow(NewFlow::StepUp(&b), &secret, ttl)
                .await,
            Err(FlowError::InvalidLifetime)
        ));
    }
    let issued = store
        .start_auth_flow(NewFlow::StepUp(&b), &secret, 300)
        .await?;
    assert!(matches!(
        store
            .start_auth_flow(NewFlow::StepUp(&b), &secret, 300)
            .await,
        Err(FlowError::Database(DbError::UniqueViolation { .. }))
    ));
    assert!(
        store
            .auth_flow_status(FlowKind::Device, &secret)
            .await?
            .is_none()
    );
    assert!(matches!(
        store.poll_device(&secret).await?,
        DevicePoll::Expired
    ));
    assert!(
        store
            .step_up_prompt(Some(issued.id), "other")
            .await?
            .is_none()
    );
    assert!(
        store
            .step_up_status(issued.id, "other", "grant")
            .await?
            .is_none()
    );
    assert!(
        store
            .step_up_status(issued.id, "user", "other")
            .await?
            .is_none()
    );
    assert_eq!(
        store
            .step_up_status(issued.id, "user", "grant")
            .await?
            .context("owner status")?
            .state,
        "pending"
    );
    let (prompt, saved) = store
        .step_up_prompt(Some(issued.id), "user")
        .await?
        .context("prompt")?;
    assert_eq!(prompt.state, "pending");
    assert!(saved == b);
    assert!(!store.consume_step_up(&secret, &b).await?);
    assert!(!store.decide_step_up(issued.id, "other", true).await?);
    assert!(store.decide_step_up(issued.id, "user", true).await?);
    assert!(!store.decide_step_up(issued.id, "user", false).await?);
    let mut wrong = binding();
    wrong.grant_id.push('x');
    assert!(!store.consume_step_up(&secret, &wrong).await?);
    let denied = Uuid::new_v4().to_string();
    let id = store
        .start_auth_flow(NewFlow::StepUp(&b), &denied, 300)
        .await?
        .id;
    assert!(store.decide_step_up(id, "user", false).await?);
    assert!(!store.consume_step_up(&denied, &b).await?);
    assert!(!store.decide_step_up(id, "user", true).await?);
    sqlx::query("UPDATE ephemeral_auth_flows SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(db.pool().primary())
        .await?;
    assert!(!store.consume_step_up(&secret, &b).await?);
    assert!(
        store
            .auth_flow_status(FlowKind::StepUp, &secret)
            .await?
            .is_none()
    );
    assert_eq!(store.prune_auth_flows(1).await?, 1);
    assert_eq!(store.prune_auth_flows(10).await?, 1);
    assert_eq!(store.prune_auth_flows(10).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn step_up_exactly_once_across_replicas() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let a = Pg18DomainStore::new(db.pool().clone());
    let b = Pg18DomainStore::new(DbPool::connect(db.pool().config().clone()).await?);
    for _ in 0..8 {
        let secret = Uuid::new_v4().to_string();
        let id = a
            .start_auth_flow(NewFlow::StepUp(&binding()), &secret, 300)
            .await?
            .id;
        assert!(b.decide_step_up(id, "user", true).await?);
        let barrier = Barrier::new(2);
        let (left, right) = tokio::try_join!(
            async {
                barrier.wait().await;
                a.consume_step_up(&secret, &binding()).await
            },
            async {
                barrier.wait().await;
                b.consume_step_up(&secret, &binding()).await
            }
        )?;
        assert_ne!(left, right);
        assert_eq!(
            a.auth_flow_status(FlowKind::StepUp, &secret)
                .await?
                .context("consumed")?
                .state,
            "consumed"
        );
        assert!(!b.consume_step_up(&secret, &binding()).await?);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn device_flow_throttles_and_consumes_bound_grant() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let code = Uuid::new_v4().to_string();
    let secret = Uuid::new_v4().to_string();
    let id = store
        .start_auth_flow(NewFlow::Device { user_code: &code }, &secret, 600)
        .await?
        .id;
    let stored: String =
        sqlx::query_scalar("SELECT f::text FROM ephemeral_auth_flows f WHERE id=$1")
            .bind(id)
            .fetch_one(db.pool().primary())
            .await?;
    assert!(!stored.contains(&secret) && !stored.contains(&code.to_ascii_uppercase()));
    assert_eq!(store.pending_device(&code.to_uppercase()).await?, Some(id));
    assert!(matches!(
        store.poll_device(&secret).await?,
        DevicePoll::Pending
    ));
    assert!(matches!(
        store.poll_device(&secret).await?,
        DevicePoll::SlowDown
    ));
    assert!(!store.decide_device(Uuid::new_v4(), &code, None).await?);
    let grant = CliGrant {
        id: Uuid::new_v4().to_string(),
        auth_mode: "local".into(),
        user_id: "user".into(),
        credential_revision: 7,
        default_project_id: "project".into(),
    };
    assert!(store.decide_device(id, &code, Some(&grant)).await?);
    assert!(!store.decide_device(id, &code, None).await?);
    assert_eq!(store.pending_device(&code).await?, None);
    assert!(!store.consume_step_up(&secret, &binding()).await?);
    let DevicePoll::Approved(saved) = store.poll_device(&secret).await? else {
        anyhow::bail!("missing approved grant")
    };
    assert_eq!(saved.id, grant.id);
    assert_eq!(saved.credential_revision, 7);
    assert!(matches!(
        store.poll_device(&secret).await?,
        DevicePoll::Expired
    ));
    let denied = Uuid::new_v4().to_string();
    let next = store
        .start_auth_flow(NewFlow::Device { user_code: &code }, &denied, 600)
        .await?
        .id;
    assert!(!store.decide_device(id, &code, Some(&grant)).await?);
    assert!(store.decide_device(next, &code, None).await?);
    assert!(matches!(
        store.poll_device(&denied).await?,
        DevicePoll::Denied
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn unlogged_rpm_slides_and_isolates_concurrent_subjects() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT relpersistence::text FROM pg_class WHERE oid='rpm_window_counters'::regclass"
        )
        .fetch_one(db.pool().primary())
        .await?,
        "u"
    );
    let subject = RpmSubject::ApiKey("shared");
    let project = RpmSubject::Project("shared");
    let operator = PrincipalScope::for_project("p", None).context("operator")?;
    let user = RpmSubject::Operator {
        user_id: "shared",
        principal: &operator,
    };
    let external = PrincipalScope::for_project("p", Some("shared".into())).context("external")?;
    assert!(matches!(
        store
            .increment_rpm(RpmSubject::Operator {
                user_id: "shared",
                principal: &external
            })
            .await,
        Err(DbError::Other(_))
    ));
    store.increment_rpm(project).await?;
    assert_eq!(store.rpm_count(user).await?, 0);
    store.increment_rpm(user).await?;
    assert_eq!(store.rpm_count(subject).await?, 0);
    let barrier = Arc::new(Barrier::new(8));
    let mut jobs = JoinSet::new();
    for _ in 0..8 {
        let replica = Pg18DomainStore::new(
            DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?,
        );
        let start = barrier.clone();
        jobs.spawn(async move {
            start.wait().await;
            let admitted = replica
                .try_admit_rpm(RpmSubject::Project("limited"), 3)
                .await?;
            for _ in 0..25 {
                replica.increment_rpm(subject).await?;
            }
            Ok::<_, DbError>(admitted)
        });
    }
    let mut successes = 0;
    while let Some(done) = jobs.join_next().await {
        successes += usize::from(done??);
    }
    assert_eq!(successes, 3);
    assert_eq!(store.rpm_count(RpmSubject::Project("limited")).await?, 3);
    assert_eq!(store.rpm_count(subject).await?, 200);
    let (hits, aligned): (i64, bool) = sqlx::query_as(
        "SELECT sum(cardinality(offsets_us)), bool_and(window_start=date_trunc('second',window_start)
                AND request_count=cardinality(offsets_us)) FROM rpm_window_counters
         WHERE scope=1 AND isfinite(window_start)",
    )
    .fetch_one(db.pool().primary())
    .await?;
    assert_eq!((hits, aligned), (200, true));
    assert_eq!(store.rpm_count(project).await?, 1);
    assert_eq!(store.rpm_count(user).await?, 1);
    sqlx::query("UPDATE rpm_window_counters SET window_start=window_start-interval '60 seconds' WHERE scope=1").execute(db.pool().primary()).await?;
    assert_eq!(store.rpm_count(subject).await?, 0);
    store.increment_rpm(subject).await?;
    assert!(store.prune_rpm_windows(500).await? > 0);
    assert_eq!(store.rpm_count(subject).await?, 1);
    assert_eq!(store.rpm_count(user).await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn routing_replicas_follow_notify_and_poll_after_disconnect() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let a = db.pool();
    let b = DbPool::connect(a.config().clone()).await?;
    let pool = a.primary();
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','https://example.invalid','')").execute(pool).await?;
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','m','manual','present','{}')").execute(pool).await?;
    sqlx::query("INSERT INTO provider_allowance_latest(provider_id,account_identity,snapshot,sampled_at,next_refresh_at,backoff_until) VALUES ('p','acct','{}',now(),now(),now()+interval '1 hour')").execute(pool).await?;
    let hub_a = Arc::new(a.connect_notify_hub().await?);
    let hub_b = Arc::new(b.connect_notify_hub().await?);
    let mut signals = hub_b.subscribe();
    let first = RoutingAvailability::attach(a.clone(), &hub_a).await?;
    let second = RoutingAvailability::attach(b.clone(), &hub_b).await?;
    let view: &dyn CeProviderAvailabilityView = &second;
    assert!(matches!(
        view.availability(" ", None),
        Err(ViewError::InvalidInput(_))
    ));
    assert_eq!(view.availability("p", Some("unknown"))?, None);
    let before = second.snapshot();
    let state = view.availability("p", Some("m"))?.context("model")?;
    assert!(state.available() && state.refresh_backoff_until.is_some());
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE providers SET credential_status='invalid',is_enabled=false WHERE id='p'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO provider_account_holds(provider_id,held,reason) VALUES ('p',true,'account_suspended')").execute(&mut *tx).await?;
    sqlx::query("INSERT INTO provider_allowance_suspensions(provider_id,model_id,evidence_at,effective_range,until_at)
        VALUES ('p','m',now(),tstzrange(now(),now()+interval '1 minute','[)'),now()+interval '1 minute')").execute(&mut *tx).await?;
    publish_availability_changed(&mut tx).await?;
    let start = Instant::now();
    tx.commit().await?;
    timeout(Duration::from_millis(500), async {
        let PgNotifySignal::Message(event) = signals.recv().await? else {
            anyhow::bail!("expected availability notification")
        };
        assert_eq!(event.channel, AVAILABILITY_CHANNEL);
        assert_eq!(event.payload, "1");
        while [&first, &second]
            .iter()
            .any(|replica| replica.snapshot().at("p", None).is_none_or(|p| p.enabled))
        {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(start.elapsed() < Duration::from_millis(500));
    let current = view
        .availability("p", Some("m"))?
        .context("updated model")?;
    assert_eq!(first.availability("p", Some("m"))?, Some(current.clone()));
    assert_eq!(current.hold_reason.as_deref(), Some("account_suspended"));
    assert!(current.account_held && current.credential_invalid && !current.available());
    let window = current
        .model
        .and_then(|m| m.suspension)
        .context("suspended")?;
    let end = window.end.context("finite model window")?;
    assert!(window.contains(end - TimeDelta::microseconds(1)));
    assert!(!window.contains(end));
    assert!(
        before
            .at("p", Some("m"))
            .context("stable snapshot")?
            .available()
    );
    let last = second.snapshot();
    Arc::into_inner(hub_b)
        .context("independent listener")?
        .shutdown()
        .await;
    refreshed(&second, &last).await?;
    // 断链通知的即时刷新已经结束；不给后续写发通知，必须靠短 TTL 再次收敛。
    sqlx::query("UPDATE providers SET is_enabled=true WHERE id='p'")
        .execute(pool)
        .await?;
    timeout(Duration::from_millis(250), async {
        while !view.availability("p", None)?.context("provider")?.enabled {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(
        !first
            .availability("p", None)?
            .context("healthy listener")?
            .enabled
    );
    first.shutdown().await?;
    second.shutdown().await?;
    Arc::into_inner(hub_a)
        .context("first listener")?
        .shutdown()
        .await;
    b.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn regression_prune_skips_busy_sentinels() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO rpm_window_counters SELECT 1,id::text,ts,n FROM generate_series(1,600) id CROSS JOIN (VALUES ('-infinity'::timestamptz,0),(now()-interval '61 seconds',1),(now(),1)) t(ts,n)").execute(pool).await?;
    assert_eq!(store.prune_rpm_windows(500).await?, 500);
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT count(*) FILTER (WHERE NOT isfinite(window_start)), count(*) FILTER (WHERE isfinite(window_start) AND window_start<=now()-interval '60 seconds'),count(*) FILTER (WHERE window_start>now()-interval '60 seconds') FROM rpm_window_counters").fetch_one(pool).await?;
    assert_eq!(counts, (600, 100, 600));
    let (deleted, accepted) = tokio::try_join!(
        store.prune_rpm_windows(500),
        store.try_admit_rpm(RpmSubject::ApiKey("5"), 2)
    )?;
    assert_eq!(deleted, 100);
    assert!(accepted);
    assert_eq!(store.rpm_count(RpmSubject::ApiKey("5")).await?, 2);
    assert_eq!(store.prune_rpm_windows(500).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn regression_step_up_rejects_empty_target() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    for b in [
        StepUpBinding {
            target_key: " ".into(),
            ..binding()
        },
        StepUpBinding {
            project_id: String::new(),
            ..binding()
        },
    ] {
        assert!(matches!(
            store
                .start_auth_flow(NewFlow::StepUp(&b), &Uuid::new_v4().to_string(), 300)
                .await,
            Err(FlowError::InvalidBinding)
        ));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn regression_alias_and_projection() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key,guarded_allowance_keys) VALUES ('p','p','openai','https://example.invalid','',ARRAY['daily'])").execute(pool).await?;
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','vendor/Model','discovered','present','{}')").execute(pool).await?;
    let hub = Arc::new(db.pool().connect_notify_hub().await?);
    let view = RoutingAvailability::attach(db.pool().clone(), &hub).await?;
    let state = view
        .availability("p", Some("model"))?
        .context("missing short alias")?;
    assert!(state.available());
    assert_eq!(state.guarded_allowance_keys.as_ref(), ["daily"]);
    assert_eq!(
        state.model.as_ref().context("resolved")?.model_id,
        "vendor/Model"
    );
    assert_eq!(
        view.availability("p", Some("VENDOR/MODEL"))?,
        Some(state.clone())
    );
    let mut tx = db.pool().begin_tx().await?;
    let spi: &dyn CeProviderAvailabilityView = &view;
    assert_eq!(
        spi.availability_in_tx(&mut tx, "p", Some("model")).await?,
        Some(state.clone())
    );
    tx.execute("INSERT INTO provider_allowance_suspensions(provider_id,model_id,evidence_at,effective_range,until_at,triggered_keys,earliest_reset_at)
        VALUES ('p','vendor/Model',now(),tstzrange(now(),now()+interval '1 minute','[)'),now()+interval '1 minute',ARRAY['daily'],now()+interval '30 seconds')",&[]).await?;
    let changed = spi
        .availability_in_tx(&mut tx, "p", Some("model"))
        .await?
        .context("transaction")?;
    assert!(!changed.available());
    let window = changed
        .model
        .and_then(|m| m.suspension)
        .context("alias suspension")?;
    assert_eq!(window.triggered_keys.as_ref(), ["daily"]);
    assert!(window.earliest_reset_at.is_some());
    assert_eq!(spi.availability("p", Some("model"))?, Some(state));
    NoopAllowanceEventHook
        .on_event_in_tx(
            &mut tx,
            AllowanceEvent {
                provider_id: "p",
                account_identity: "account",
                occurred_at: Utc::now(),
                kind: AllowanceEventKind::Suspended {
                    model_id: Some("vendor/Model"),
                    window: &window,
                },
            },
        )
        .await?;
    tx.execute("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','other/Model','manual','present','{}')",&[]).await?;
    assert_eq!(
        spi.availability_in_tx(&mut tx, "p", Some("model")).await?,
        None
    );
    assert!(
        spi.availability_in_tx(&mut tx, "p", Some("Other/Model"))
            .await?
            .context("full alias")?
            .available()
    );
    tx.rollback().await?;
    view.shutdown().await?;
    Arc::into_inner(hub).context("listener")?.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn flow_capacity_oldest_prompt_and_device_replay() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let a = Pg18DomainStore::new(db.pool().clone());
    let b = Pg18DomainStore::new(DbPool::connect(db.pool().config().clone()).await?);
    let mut ids = Vec::new();
    for ttl in (201..=208).rev() {
        ids.push(
            a.start_auth_flow(
                NewFlow::StepUp(&binding()),
                &Uuid::new_v4().to_string(),
                ttl,
            )
            .await?
            .id,
        );
    }
    assert_eq!(
        b.step_up_prompt(None, "user")
            .await?
            .context("pending")?
            .0
            .id,
        ids[7]
    );
    assert!(b.decide_step_up(ids[7], "user", true).await?);
    assert_eq!(
        a.step_up_prompt(None, "user")
            .await?
            .context("pending")?
            .0
            .id,
        ids[6]
    );
    assert!(matches!(
        a.start_auth_flow(
            NewFlow::StepUp(&binding()),
            &Uuid::new_v4().to_string(),
            300
        )
        .await,
        Err(FlowError::Capacity)
    ));
    assert!(b.decide_step_up(ids[6], "user", false).await?);
    a.start_auth_flow(
        NewFlow::StepUp(&binding()),
        &Uuid::new_v4().to_string(),
        300,
    )
    .await?;
    // 8 个活跃 + 1 个被拒绝的申请。队列满时仅回收最早结束的终态记录。
    sqlx::query("INSERT INTO ephemeral_auth_flows(flow_kind,lookup_key_hash,state,payload_json,expires_at)
        SELECT 'cli_step_up',uuidv7()::text,'pending',jsonb_build_object('user_id',i::text),now()+interval '5 minutes'
        FROM generate_series(1,1015) i").execute(pool).await?;
    let other = StepUpBinding {
        user_id: "other".into(),
        ..binding()
    };
    a.start_auth_flow(NewFlow::StepUp(&other), &Uuid::new_v4().to_string(), 300)
        .await?;
    assert!(a.step_up_status(ids[6], "user", "grant").await?.is_none());
    assert!(matches!(
        b.start_auth_flow(NewFlow::StepUp(&other), &Uuid::new_v4().to_string(), 300)
            .await,
        Err(FlowError::Capacity)
    ));
    let secret = Uuid::new_v4().to_string();
    let code = Uuid::new_v4().to_string();
    let device = || NewFlow::Device { user_code: &code };
    for ttl in [-1, 0, 601] {
        assert!(matches!(
            a.start_auth_flow(device(), &secret, ttl).await,
            Err(FlowError::InvalidLifetime)
        ));
    }
    assert!(matches!(
        a.start_auth_flow(device(), " ", 600).await,
        Err(FlowError::InvalidBinding)
    ));
    assert!(matches!(
        a.start_auth_flow(NewFlow::Device { user_code: " " }, &secret, 600)
            .await,
        Err(FlowError::InvalidBinding)
    ));
    let expired = a
        .start_auth_flow(device(), &Uuid::new_v4().to_string(), 600)
        .await?;
    sqlx::query("UPDATE ephemeral_auth_flows SET expires_at=clock_timestamp() WHERE id=$1")
        .bind(expired.id)
        .execute(pool)
        .await?;
    let fresh = b.start_auth_flow(device(), &secret, 600).await?;
    assert_eq!(a.pending_device(&code).await?, Some(fresh.id));
    sqlx::query("UPDATE ephemeral_auth_flows SET payload_json=jsonb_build_object('interval',600,'next_poll',expires_at) WHERE id=$1").bind(fresh.id).execute(pool).await?;
    assert!(matches!(
        a.poll_device(&secret).await?,
        DevicePoll::SlowDown
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT (payload_json->>'interval')::int FROM ephemeral_auth_flows WHERE id=$1"
        )
        .bind(fresh.id)
        .fetch_one(pool)
        .await?,
        600
    );
    let grant = CliGrant {
        id: Uuid::new_v4().to_string(),
        auth_mode: "local".into(),
        user_id: "user".into(),
        credential_revision: 1,
        default_project_id: "project".into(),
    };
    assert!(a.decide_device(fresh.id, &code, Some(&grant)).await?);
    let start = Barrier::new(2);
    let pair = tokio::try_join!(
        async {
            start.wait().await;
            a.poll_device(&secret).await
        },
        async {
            start.wait().await;
            b.poll_device(&secret).await
        }
    )?;
    assert!(matches!(
        pair,
        (DevicePoll::Approved(_), DevicePoll::Expired)
            | (DevicePoll::Expired, DevicePoll::Approved(_))
    ));
    sqlx::query("INSERT INTO ephemeral_auth_flows(flow_kind,lookup_key_hash,user_code,state,payload_json,expires_at)
        SELECT 'cli_device_flow',uuidv7()::text,uuidv7()::text,'pending','{}',now()+interval '10 minutes' FROM generate_series(1,1024)").execute(pool).await?;
    assert!(matches!(
        b.start_auth_flow(device(), &Uuid::new_v4().to_string(), 600)
            .await,
        Err(FlowError::Capacity)
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn rpm_atomic_layers_retry_after_and_input_boundaries() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    for id in ["", " ", " x", "x "] {
        assert!(matches!(
            store.try_admit_rpm(RpmSubject::ApiKey(id), 1).await,
            Err(DbError::Other(_))
        ));
    }
    let project = RpmSubject::Project("project");
    let key = RpmSubject::ApiKey("key");
    let principal = PrincipalScope::for_project("project", None).context("operator")?;
    let user = RpmSubject::Operator {
        principal: &principal,
        user_id: "operator",
    };
    let zero = store
        .admit_rpm(&[(project, 0), (key, 1)])
        .await?
        .context("limit zero")?;
    assert_eq!((zero.subject_index, zero.retry_after_secs), (0, 1));
    assert_eq!(store.prune_idle_rpm_subjects(10).await?, 2);
    assert!(matches!(
        store.admit_rpm(&[(project, 1), (project, 1)]).await,
        Err(DbError::Other(_))
    ));
    let fwd = [(project, 10), (key, 5), (user, 1)];
    let rev = [(user, 1), (key, 5), (project, 10)];
    let (left, right) = tokio::try_join!(store.admit_rpm(&fwd), store.admit_rpm(&rev))?;
    assert_ne!(left.is_some(), right.is_some());
    let rejected = left.or(right).context("rejected")?;
    assert!([0, 2].contains(&rejected.subject_index));
    assert!((59..=60).contains(&rejected.retry_after_secs));
    for subject in [project, key, user] {
        assert_eq!(store.rpm_count(subject).await?, 1);
    }
    sqlx::query("INSERT INTO rpm_window_counters VALUES (1,'key',now()-interval '45 seconds',1),(1,'key',now()-interval '30 seconds',2)").execute(db.pool().primary()).await?;
    let rejection = store
        .admit_rpm(&[(project, 10), (key, 2), (user, 2)])
        .await?
        .context("reduced limit")?;
    assert_eq!(rejection.subject_index, 1);
    assert!((29..=30).contains(&rejection.retry_after_secs));
    assert_eq!(store.rpm_count(project).await?, 1);
    assert_eq!(store.rpm_count(user).await?, 1);
    assert_eq!(store.prune_idle_rpm_subjects(10).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn rpm_partial_seconds_preserve_open_left_closed_right_window() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    sqlx::query(
        "INSERT INTO rpm_window_counters VALUES
         (1,'edge','2026-01-01 00:00:00Z',3,ARRAY[0,500000,999999]),
         (1,'edge','2026-01-01 00:01:00Z',3,ARRAY[0,500000,999999]),
         (1,'edge','2026-01-01 00:00:00.500000Z',2,NULL),
         (1,'edge','2026-01-01 00:00:00.500001Z',2,NULL)",
    )
    .execute(pool)
    .await?;
    let hits: Vec<i32> = sqlx::query_scalar(
        "SELECT hits FROM rpm_window_hits(1::smallint,'edge','2026-01-01 00:01:00.5Z') ORDER BY started",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(hits, [1, 2, 2]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn monotonic_database_clock_and_model_states() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','https://example.invalid','')").execute(pool).await?;
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','v/M','discovered','present','{}')").execute(pool).await?;
    sqlx::query("INSERT INTO provider_allowance_latest(provider_id,account_identity,snapshot,sampled_at,next_refresh_at,backoff_until) VALUES ('p','acct','{}',now(),now(),now()+interval '1 minute')").execute(pool).await?;
    sqlx::query("INSERT INTO provider_allowance_suspensions(provider_id,model_id,evidence_at,effective_range,until_at)
        VALUES ('p','v/M',now(),tstzrange(now(),now()+interval '1 minute','[)'),now()+interval '1 minute'),
               ('p',NULL,now(),tstzrange(now()+interval '2 minutes',NULL,'[)'),NULL)").execute(pool).await?;
    let hub = Arc::new(db.pool().connect_notify_hub().await?);
    let view = RoutingAvailability::attach(db.pool().clone(), &hub).await?;
    let initial = view.snapshot();
    for (presence, policy, status, enabled) in [
        ("missing", "auto", None, false),
        ("present", "auto", Some("deprecated"), false),
        ("present", "force_disabled", None, false),
        ("missing", "force_enabled", None, true),
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE provider_models SET presence=$1,selection_policy=$2,lifecycle_status=$3",
        )
        .bind(presence)
        .bind(policy)
        .bind(status)
        .execute(&mut *tx)
        .await?;
        let prior = view.snapshot();
        publish_availability_changed(&mut tx).await?;
        tx.commit().await?;
        refreshed(&view, &prior).await?;
        let state = view
            .availability("p", Some("m"))?
            .and_then(|s| s.model)
            .context("model")?;
        assert_eq!(state.enabled, enabled);
        assert!(state.suspension.is_some());
    }
    view.shutdown().await?;
    Arc::into_inner(hub).context("hub")?.shutdown().await;
    // 仅推进副本单调时钟，不改变本机墙钟或数据库。快照必须按数据库采样点相对推进。
    tokio::time::pause();
    assert!(!initial.at("p", Some("M")).context("model")?.available());
    tokio::time::advance(Duration::from_secs(61)).await;
    let recovered = initial.at("p", Some("M")).context("model")?;
    assert!(recovered.available() && recovered.refresh_backoff_until.is_none());
    tokio::time::advance(Duration::from_secs(60)).await;
    let suspended = initial.at("p", None).context("provider")?;
    assert!(!suspended.available());
    assert!(suspended.suspension.context("open window")?.end.is_none());
    tokio::time::resume();
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn notification_lag_during_initial_read_reconciles() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let solo = DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?;
    let held = solo.primary().acquire().await?;
    let hub = Arc::new(db.pool().connect_notify_hub().await?);
    hub.listen("overflow_fence").await?;
    let mut sub = hub.subscribe();
    let inject = async {
        // 首次加载正在等待唯一的连接。挤掉唯一的可用性通知，剩余消息全属其他频道。
        hub.listen(AVAILABILITY_CHANNEL).await?;
        PgNotifyHub::notify(db.pool().primary(), AVAILABILITY_CHANNEL, "1").await?;
        sqlx::query("SELECT pg_notify('overflow_fence',n::text) FROM generate_series(1,512) n")
            .execute(db.pool().primary())
            .await?;
        timeout(Duration::from_secs(3), async {
            loop {
                match sub.recv().await {
                    Ok(PgNotifySignal::Message(event))
                        if event.channel == "overflow_fence" && event.payload == "512" =>
                    {
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        anyhow::bail!("listener closed")
                    }
                    _ => continue,
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        drop(held);
        Ok::<_, anyhow::Error>(())
    };
    let (view, ()) =
        tokio::try_join!(biased; RoutingAvailability::attach(solo.clone(),&hub),inject)?;
    let first = view.snapshot();
    refreshed(&view, &first).await?;
    view.shutdown().await?;
    PgNotifyHub::notify(db.pool().primary(), AVAILABILITY_CHANNEL, "1").await?;
    PgNotifyHub::notify(db.pool().primary(), "overflow_fence", "after").await?;
    assert!(
        matches!(timeout(Duration::from_secs(2),sub.recv()).await??,PgNotifySignal::Message(event) if event.payload=="after")
    );
    Arc::into_inner(hub).context("listener")?.shutdown().await;
    solo.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn queued_attach_and_real_disconnect_reconcile() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool();
    let name = format!("availability-test-{}", Uuid::new_v4());
    let hub = Arc::new(PgNotifyHub::connect_with_app_name(pool.listen_url(), &name).await?);
    let mut signals = hub.subscribe();
    hub.listen("reconnect_fence").await?;
    let disconnect = || async {
        let killed:Vec<bool>=sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name=$1 AND pid<>pg_backend_pid()")
            .bind(&name).fetch_all(pool.direct()).await?;
        assert_eq!(killed, [true]);
        Ok::<_, anyhow::Error>(())
    };
    disconnect().await?;
    assert_eq!(
        timeout(Duration::from_secs(3), signals.recv()).await??,
        PgNotifySignal::Disconnected
    );
    assert_eq!(
        hub.listen(AVAILABILITY_CHANNEL).await?,
        ListenStatus::QueuedForReconnect
    );
    let view = RoutingAvailability::attach(pool.clone(), &hub).await?;
    assert_eq!(
        timeout(Duration::from_secs(3), signals.recv()).await??,
        PgNotifySignal::Reconnected
    );
    let before = view.snapshot();
    refreshed(&view, &before).await?;
    disconnect().await?;
    assert_eq!(
        timeout(Duration::from_secs(3), signals.recv()).await??,
        PgNotifySignal::Disconnected
    );
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','https://example.invalid','')").execute(pool.primary()).await?;
    assert_eq!(
        timeout(Duration::from_secs(3), signals.recv()).await??,
        PgNotifySignal::Reconnected
    );
    let prior = view.snapshot();
    refreshed(&view, &prior).await?;
    assert!(
        view.availability("p", None)?
            .context("missed update")?
            .available()
    );
    let healthy = view.snapshot();
    // 恢复通知后未发信号的写入不应触发短 TTL 对账，发出信号后则应及时可见。
    sqlx::query("UPDATE providers SET is_enabled=false WHERE id='p'")
        .execute(pool.primary())
        .await?;
    if let Ok(early) = timeout(Duration::from_millis(300), refreshed(&view, &healthy)).await {
        early?;
        anyhow::bail!("listener stayed in degraded polling mode after reconnect");
    }
    PgNotifyHub::notify(pool.primary(), AVAILABILITY_CHANNEL, "1").await?;
    refreshed(&view, &healthy).await?;
    assert!(
        !view
            .availability("p", None)?
            .context("resubscribed")?
            .available()
    );
    view.shutdown().await?;
    Arc::into_inner(hub).context("listener")?.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn noop_hook_has_no_state() -> Result<()> {
    assert_eq!(std::mem::size_of::<NoopAllowanceEventHook>(), 0);
    NoopAllowanceEventHook
        .on_event(AllowanceEvent {
            provider_id: "p",
            account_identity: "account",
            occurred_at: Utc::now(),
            kind: AllowanceEventKind::ResetSettled {
                request_id: "request",
                succeeded: true,
            },
        })
        .await?;
    Ok(())
}
