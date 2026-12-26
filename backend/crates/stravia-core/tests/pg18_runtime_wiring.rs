use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use std::{sync::Arc, time::Duration};
use stravia_core::{
    db::models::{
        AllowanceSuspensionState, ProviderAccountHoldEvidence, ProviderCredentialVersion,
        UpdateProvider, UpsertOAuthCredential,
    },
    provider_models::{
        NewProviderModelRecord, ProviderModelPresence, ProviderModelSelectionPolicy,
        ProviderModelSourceKind, SnapshotState,
    },
    storage::pg18::{
        Pg18DomainStore,
        ephemeral_auth_flows::{FlowError, NewFlow, StepUpBinding},
        provider_allowances::Latest,
        routing_availability::{RoutingAvailability, publish_availability_changed},
    },
    storage::traits::BindingChanges,
};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_db::{DbPool, PgNotifyHub, PgNotifySignal};
use stravia_runtime_contract::{db::DbError, provider_availability::ProviderAvailability};
use tokio::{sync::Barrier, task::JoinSet, time::timeout};
use uuid::Uuid;

const BOUND: Duration = Duration::from_millis(500);

async fn converged(
    views: [&RoutingAvailability; 2],
    predicate: impl Fn(&ProviderAvailability) -> bool,
) -> Result<()> {
    timeout(BOUND, async {
        while !views.iter().all(|view| {
            view.snapshot()
                .at("p", Some("model"))
                .as_ref()
                .is_some_and(&predicate)
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn real_writers_publish_only_committed_availability() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let a = db.pool();
    let b = DbPool::connect(a.config().clone()).await?;
    let store = Pg18DomainStore::new(a.clone());
    let providers = store.providers();
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','https://example.invalid','')").execute(a.primary()).await?;
    sqlx::query("INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','vendor/Model','manual','present','{}')").execute(a.primary()).await?;
    // 坏行不可用，但仍参与短名消歧；其他模型的初载和后续通知必须正常。
    sqlx::query(r#"INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','bad/short','manual','present','{"modalities":1}'), ('p','ok/short','manual','present','{}')"#).execute(a.primary()).await?;
    let hub_a = Arc::new(a.connect_notify_hub().await?);
    let hub_b = Arc::new(b.connect_notify_hub().await?);
    let first = RoutingAvailability::attach(a.clone(), &hub_a).await?;
    let second = RoutingAvailability::attach(b.clone(), &hub_b).await?;
    let views = [&first, &second];
    converged(views, ProviderAvailability::available).await?;
    for view in views {
        let snapshot = view.snapshot();
        assert!(snapshot.at("p", Some("bad/short")).is_none());
        assert!(snapshot.at("p", Some("short")).is_none());
        assert!(
            snapshot
                .at("p", Some("ok/short"))
                .context("healthy model")?
                .available()
        );
    }
    store
        .routes()
        .put_batch(
            vec![],
            BindingChanges {
                models: vec![NewProviderModelRecord {
                    provider_id: "p".into(),
                    model_id: "batch".into(),
                    source_kind: ProviderModelSourceKind::Manual,
                    snapshot_state: SnapshotState::Local,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: Default::default(),
                }],
                ..Default::default()
            },
        )
        .await?;
    timeout(BOUND, async {
        while !views.iter().all(|view| {
            view.snapshot()
                .at("p", Some("batch"))
                .is_some_and(|m| m.available())
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    // 用后提交的标记确定事件顺序，不用延时猜测回滚是否广播。
    hub_b.listen("rollback_barrier").await?;
    let mut events = hub_b.subscribe();
    let mut tx = a.primary().begin().await?;
    sqlx::query("UPDATE providers SET is_enabled=false WHERE id='p'")
        .execute(&mut *tx)
        .await?;
    publish_availability_changed(&mut tx).await?;
    tx.rollback().await?;
    PgNotifyHub::notify(a.primary(), "rollback_barrier", "barrier").await?;
    assert!(
        matches!(timeout(BOUND, events.recv()).await??, PgNotifySignal::Message(event) if event.channel == "rollback_barrier" && event.payload == "barrier")
    );
    for enabled in [false, true] {
        providers
            .update(
                "p",
                UpdateProvider {
                    is_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await?;
        converged(views, |state| state.enabled == enabled).await?;
    }
    for policy in [
        ProviderModelSelectionPolicy::ForceDisabled,
        ProviderModelSelectionPolicy::Auto,
    ] {
        let model = store
            .provider_models()
            .get("p", "vendor/Model")
            .await?
            .context("model")?;
        store
            .provider_models()
            .update_selection_policy("p", &model.model_id, policy, model.revision, None)
            .await?;
        converged(views, |state| {
            state.available() == (policy == ProviderModelSelectionPolicy::Auto)
        })
        .await?;
    }
    providers
        .replace_guarded_allowance_keys("p", &["daily".into()])
        .await?;
    converged(views, |state| {
        state.guarded_allowance_keys.as_ref() == ["daily"]
    })
    .await?;
    // 写入副本壁钟比数据库快 5 秒。证据应保留原始时间，但两层暂停都应在提交后立即生效。
    let now: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT clock_timestamp() + interval '5 seconds'")
            .fetch_one(a.primary())
            .await?;
    let version = ProviderCredentialVersion {
        provider_revision: providers.get("p").await?.context("provider")?.revision,
        oauth_status_version: None,
    };
    let suspension = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some(now.to_rfc3339()),
        triggered_keys: vec!["daily".into()],
        earliest_reset_at: None,
        evidence_completed_at: now.timestamp_micros(),
    };
    assert!(
        providers
            .write_allowance_suspension("p", version, &suspension, &suspension.triggered_keys)
            .await?
    );
    converged(views, |state| {
        state.suspension.is_some() && !state.available()
    })
    .await?;
    assert_eq!(
        providers
            .allowance_suspension("p")
            .await?
            .context("provider evidence")?
            .evidence_completed_at,
        now.timestamp_micros()
    );
    providers.replace_guarded_allowance_keys("p", &[]).await?;
    converged(views, |state| {
        state.guarded_allowance_keys.is_empty() && state.available()
    })
    .await?;
    assert!(
        store
            .save_latest_allowance(&Latest {
                provider_id: "p".into(),
                account_identity: "acct".into(),
                snapshot: serde_json::json!({}),
                sampled_at: now,
                next_refresh_at: now,
                backoff_until: Some(now + TimeDelta::hours(1)),
                lease_owner: None,
                lease_until: None,
            })
            .await?
    );
    converged(views, |state| {
        state.refresh_backoff_until.is_some() && state.available()
    })
    .await?;
    providers
        .record_model_allowance_suspension(
            "p",
            "vendor/Model",
            now.timestamp_micros(),
            now.timestamp_millis() + 60_000,
        )
        .await?;
    converged(views, |state| {
        state
            .model
            .as_ref()
            .is_some_and(|model| model.suspension.is_some())
    })
    .await?;
    let stored: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT evidence_at FROM provider_allowance_suspensions WHERE provider_id='p' AND model_id='vendor/Model'").fetch_one(a.primary()).await?;
    assert_eq!(stored, now);
    providers
        .clear_model_allowance_suspensions("p", None, now.timestamp_micros())
        .await?;
    converged(views, ProviderAvailability::available).await?;
    let mut evidence = ProviderAccountHoldEvidence {
        provider_revision: version.provider_revision,
        oauth_connection_id: None,
        started_at_micros: now.timestamp_micros(),
        reason: stravia_vendor_sdk::AccountHoldReason::VerificationRequired,
        source_operation: "test".into(),
        account_label: None,
        action_url: None,
        learn_more_url: None,
    };
    for verified in [true, false] {
        assert!(providers.record_account_hold("p", &evidence).await?);
        converged(views, |state| state.account_held && !state.available()).await?;
        evidence.started_at_micros += 1;
        if verified {
            assert!(
                providers
                    .resolve_verified_account_hold("p", evidence.started_at_micros)
                    .await?
            );
        } else {
            assert!(
                providers
                    .clear_account_hold("p", evidence.started_at_micros)
                    .await?
            );
        }
        converged(views, ProviderAvailability::available).await?;
        evidence.started_at_micros += 1;
    }
    for bind in [false, true] {
        let expected = ProviderCredentialVersion {
            provider_revision: providers.get("p").await?.context("provider")?.revision,
            oauth_status_version: None,
        };
        assert!(providers.mark_credential_invalid("p", expected).await?);
        converged(views, |state| {
            state.credential_invalid && !state.available()
        })
        .await?;
        if bind {
            let revision = providers
                .get("p")
                .await?
                .context("invalid provider")?
                .revision;
            providers
                .bind_oauth(
                    "p",
                    revision,
                    UpsertOAuthCredential {
                        driver_key: "driver".into(),
                        scheme: "authorization_code".into(),
                        access_token: Uuid::new_v4().to_string(),
                        refresh_token: None,
                        expires_at: None,
                        resource_url: None,
                        subject_id: None,
                        scopes: None,
                        meta: None,
                    },
                )
                .await?;
        } else {
            providers.clear_credential_invalid("p").await?;
        }
        converged(views, ProviderAvailability::available).await?;
    }
    providers.delete("p").await?;
    timeout(BOUND, async {
        while views.iter().any(|v| v.snapshot().at("p", None).is_some()) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    first.shutdown().await?;
    second.shutdown().await?;
    Arc::into_inner(hub_a)
        .context("first listener")?
        .shutdown()
        .await;
    Arc::into_inner(hub_b)
        .context("second listener")?
        .shutdown()
        .await;
    b.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn auth_flow_retries_only_serialization_failures() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let store = Pg18DomainStore::new(db.pool().clone());
    // 序列不随事务回滚：首次 40001 后成功，随后 40P01 必须立即返回而不是被重放。
    sqlx::raw_sql(
        "CREATE SEQUENCE flow_attempt;
        CREATE FUNCTION fail_flow_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE n bigint := nextval('flow_attempt');
        BEGIN
            IF n = 1 THEN RAISE serialization_failure; END IF;
            IF n = 3 THEN RAISE deadlock_detected; END IF;
            IF n >= 5 THEN RAISE serialization_failure; END IF;
            RETURN NEW;
        END $$;
        CREATE TRIGGER flow_attempt BEFORE INSERT ON ephemeral_auth_flows
            FOR EACH ROW EXECUTE FUNCTION fail_flow_attempt();",
    )
    .execute(pool)
    .await?;
    let credential = Uuid::new_v4().to_string();
    let start = || {
        store.start_auth_flow(
            NewFlow::Device {
                user_code: "test-code",
            },
            &credential,
            300,
        )
    };
    assert_eq!(start().await?.state, "pending");
    let attempts =
        || sqlx::query_scalar::<_, i64>("SELECT last_value FROM flow_attempt").fetch_one(pool);
    assert_eq!(attempts().await?, 2);
    assert!(matches!(
        start().await,
        Err(FlowError::Database(DbError::SerializationConflict(_)))
    ));
    assert_eq!(attempts().await?, 3);
    assert!(matches!(
        start().await,
        Err(FlowError::Database(DbError::UniqueViolation { .. }))
    ));
    assert_eq!(attempts().await?, 4);
    assert!(matches!(
        start().await,
        Err(FlowError::Database(DbError::SerializationConflict(_)))
    ));
    assert_eq!(attempts().await?, 13, "initial attempt plus eight retries");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires PG 18"]
async fn serializable_starts_retry_and_preserve_per_user_capacity() -> Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let barrier = Arc::new(Barrier::new(8));
    let binding = Arc::new(StepUpBinding {
        user_id: "user".into(),
        grant_id: "grant".into(),
        operation_id: "operation".into(),
        target_key: "target".into(),
        project_id: "project".into(),
        canonical_body_hash: "body".into(),
    });
    let mut tasks = JoinSet::new();
    for _ in 0..8 {
        let (store, binding, barrier) = (store.clone(), binding.clone(), barrier.clone());
        tasks.spawn(async move {
            let credential = Uuid::new_v4().to_string();
            barrier.wait().await;
            store
                .start_auth_flow(NewFlow::StepUp(&binding), &credential, 300)
                .await
        });
    }
    while let Some(task) = tasks.join_next().await {
        assert_eq!(task??.state, "pending");
    }
    assert!(matches!(
        store
            .start_auth_flow(NewFlow::StepUp(&binding), &Uuid::new_v4().to_string(), 300)
            .await,
        Err(FlowError::Capacity)
    ));
    Ok(())
}
