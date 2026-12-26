use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use std::{sync::Arc, time::Duration};
use stravia_core::{
    storage::{
        cli_grants::CliGrant,
        pg18::{
            Pg18DomainStore,
            ephemeral_auth_flows::{DevicePoll, FlowError, FlowKind, NewFlow, StepUpBinding},
            routing_availability::{
                AVAILABILITY_CHANNEL, RoutingAvailability, publish_availability_changed,
            },
            rpm_window_counters::RpmSubject,
        },
    },
    test_support::Pg18V2TestDb,
};
use stravia_db::{DbPool, PgNotifySignal};
use stravia_runtime_contract::{
    db::DbError,
    domain_view::ViewError,
    principal::PrincipalScope,
    provider_availability::{
        AllowanceEvent, AllowanceEventHook, CeProviderAvailabilityView, NoopAllowanceEventHook,
    },
};
use tokio::{
    sync::Barrier,
    task::JoinSet,
    time::{Instant, timeout},
};
use uuid::Uuid;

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
    assert!(store.step_up_prompt(issued.id, "other").await?.is_none());
    let (prompt, saved) = store
        .step_up_prompt(issued.id, "user")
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
        while [&first, &second].iter().any(|replica| {
            replica
                .snapshot()
                .at("p", None, Utc::now())
                .is_none_or(|p| p.enabled)
        }) {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(start.elapsed() < Duration::from_millis(500));
    let current = view
        .availability("p", Some("m"))?
        .context("updated model")?;
    assert_eq!(first.availability("p", Some("m"))?, Some(current));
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
            .at("p", Some("m"), Utc::now())
            .context("stable snapshot")?
            .available()
    );
    let last = second.snapshot();
    Arc::into_inner(hub_b)
        .context("independent listener")?
        .shutdown()
        .await;
    timeout(Duration::from_millis(500), async {
        while Arc::ptr_eq(&last, &second.snapshot()) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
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
    drop((first, second));
    Arc::into_inner(hub_a)
        .context("first listener")?
        .shutdown()
        .await;
    b.close().await;
    Ok(())
}

#[test]
fn noop_hook_has_no_state() {
    assert_eq!(std::mem::size_of::<NoopAllowanceEventHook>(), 0);
    NoopAllowanceEventHook.on_event(AllowanceEvent::ResetSettled {
        provider_id: "p",
        request_id: "request",
        succeeded: true,
    });
}
