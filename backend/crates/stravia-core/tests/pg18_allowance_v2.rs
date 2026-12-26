use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use stravia_core::{
    db::models::ProviderAccountHoldEvidence,
    storage::pg18::{Pg18DomainStore, provider_allowances::*},
    storage::traits::StorageBootstrap,
};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_db::{CE_MONTHLY_PARTITION_TABLES, DbPool, PartitionMaintainer, map_sqlx_error};
use stravia_runtime_contract::db::DbError;

async fn setup() -> Result<(Pg18V2TestDb, Pg18DomainStore)> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    sqlx::query(
        "INSERT INTO providers(id,name,protocol,base_url,api_key)
        SELECT id,id,'openai','https://example.invalid','' FROM unnest(ARRAY['a','b','c']) id",
    )
    .execute(db.pool().primary())
    .await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    Ok((db, store))
}

fn sample() -> Sample {
    Sample {
        provider_id: "a".into(),
        account_identity: "acct".into(),
        model_id: None,
        raw_item_key: "daily".into(),
        item_kind: "credits".into(),
        window_seconds: Some(86400),
        pool_group: None,
        condition: None,
        item_state: "active".into(),
        reset_mode: Some("rolling".into()),
        event_kind: "refresh".into(),
        used_value: Some(Decimal::new(1, 1) + Decimal::new(2, 1)),
        remaining_value: Some("1234567890.123456789".parse().unwrap()),
        limit_value: None,
        used_percent: None,
        amount_unit: None,
        currency: None,
        reset_at: Some("2043-03-01T00:00:00.123456789Z".parse().unwrap()),
        sampled_at: DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap(),
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn health_requires_all_migrations_and_allowance_tables() -> Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    // 在隔离克隆中还原 0001 状态，保留原始基线校验和及业务数据。
    sqlx::query("DELETE FROM _stravia_migrations WHERE version=2")
        .execute(pool)
        .await?;
    assert!(!store.health().await?.schema_compatible);
    sqlx::query(
        "DROP TABLE provider_allowance_latest, provider_allowance_samples_v2,
                 provider_allowance_reset_requests, provider_allowance_reset_baselines",
    )
    .execute(pool)
    .await?;
    let v1 = store.health().await?;
    assert!(v1.can_connect && v1.writable && !v1.schema_compatible);
    store.bootstrap().await?;
    assert!(store.health().await?.schema_compatible);
    assert_eq!(store.latest_allowance("a").await?, None);
    for version in [1_i64, 2] {
        let original: String =
            sqlx::query_scalar("SELECT checksum FROM _stravia_migrations WHERE version=$1")
                .bind(version)
                .fetch_one(pool)
                .await?;
        sqlx::query("UPDATE _stravia_migrations SET checksum='drift' WHERE version=$1")
            .bind(version)
            .execute(pool)
            .await?;
        assert!(!store.health().await?.schema_compatible);
        sqlx::query("UPDATE _stravia_migrations SET checksum=$2 WHERE version=$1")
            .bind(version)
            .bind(original)
            .execute(pool)
            .await?;
    }
    for table in [
        "provider_allowance_latest",
        "provider_allowance_samples_v2",
        "provider_allowance_reset_requests",
        "provider_allowance_reset_baselines",
    ] {
        assert!(store.health().await?.schema_compatible);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {table} RENAME TO hidden_table"
        )))
        .execute(pool)
        .await?;
        assert!(!store.health().await?.schema_compatible, "missing {table}");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE hidden_table RENAME TO {table}"
        )))
        .execute(pool)
        .await?;
    }
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn sample_key_isolation_and_timestamp_precision() -> Result<()> {
    let (db, store) = setup().await?;
    let mut s = sample();
    s.sampled_at += TimeDelta::nanoseconds(123_456_789);
    let interval = TimeDelta::minutes(5);
    let variants = [
        s.clone(),
        Sample {
            account_identity: "other".into(),
            ..s.clone()
        },
        Sample {
            model_id: Some("m1".into()),
            ..s.clone()
        },
        Sample {
            model_id: Some("m2".into()),
            ..s.clone()
        },
        Sample {
            raw_item_key: "weekly".into(),
            ..s.clone()
        },
        Sample {
            item_kind: "requests".into(),
            ..s.clone()
        },
        Sample {
            window_seconds: None,
            ..s.clone()
        },
        Sample {
            window_seconds: Some(18000),
            ..s.clone()
        },
        Sample {
            pool_group: Some("g1".into()),
            ..s.clone()
        },
    ];
    for variant in &variants {
        assert!(store.record_allowance_sample(variant, interval).await?);
        assert!(!store.record_allowance_sample(variant, interval).await?);
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(*) FILTER (WHERE is_heartbeat) FROM provider_allowance_samples_v2",
    )
    .fetch_one(db.pool().primary())
    .await?;
    assert_eq!(counts, (variants.len() as i64, 0));
    let mut next = s.clone();
    next.sampled_at -= TimeDelta::microseconds(1);
    next.used_value = None;
    assert!(!store.record_allowance_sample(&next, interval).await?);
    // 两个读数的纳秒尾差落入同一微秒，不足以触发 1 微秒心跳。
    next = s;
    next.sampled_at += TimeDelta::nanoseconds(100);
    assert!(
        !store
            .record_allowance_sample(&next, TimeDelta::microseconds(1))
            .await?
    );
    next.sampled_at += TimeDelta::microseconds(1);
    assert!(
        store
            .record_allowance_sample(&next, TimeDelta::microseconds(1))
            .await?
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn exact_samples_change_heartbeat_and_account_isolation() -> Result<()> {
    let (db, store) = setup().await?;
    let mut s = sample();
    let interval = TimeDelta::minutes(5);
    let (first, second) = tokio::join!(
        store.record_allowance_sample(&s, interval),
        store.record_allowance_sample(&s, interval)
    );
    assert_ne!(first?, second?);
    s.sampled_at += TimeDelta::minutes(1);
    assert!(!store.record_allowance_sample(&s, interval).await?);
    s.used_value = Some(Decimal::new(4, 1));
    assert!(store.record_allowance_sample(&s, interval).await?);
    s.sampled_at += interval;
    assert!(store.record_allowance_sample(&s, interval).await?);
    s.account_identity = "other".into();
    assert!(store.record_allowance_sample(&s, interval).await?);
    let rows: Vec<(Decimal,Decimal,bool)> = sqlx::query_as("SELECT used_value,remaining_value,is_heartbeat FROM provider_allowance_samples_v2 WHERE account_identity='acct' ORDER BY sampled_at")
        .fetch_all(db.pool().primary()).await?;
    let exact: Decimal = "1234567890.123456789".parse()?;
    assert_eq!(
        rows,
        vec![
            (Decimal::new(3, 1), exact, false),
            (Decimal::new(4, 1), exact, false),
            (Decimal::new(4, 1), exact, true)
        ]
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn monthly_partition_prebuild_and_concurrent_detach() -> Result<()> {
    let (db, store) = setup().await?;
    let mut s = sample();
    s.sampled_at = "2042-03-01T00:00:00Z".parse()?;
    let interval = TimeDelta::minutes(1);
    assert!(matches!(
        store.record_allowance_sample(&s, interval).await,
        Err(DbError::CheckViolation { .. })
    ));
    let maintainer = PartitionMaintainer::new(db.pool().direct().clone());
    let table = "provider_allowance_samples_v2";
    let spec = CE_MONTHLY_PARTITION_TABLES
        .iter()
        .find(|spec| spec.parent_table == table)
        .context("monthly spec")?;
    assert!(!maintainer.has_default_partition(table).await?);
    let parts = maintainer
        .ensure_monthly_partitions(spec, s.sampled_at)
        .await?;
    assert_eq!(parts[0], "provider_allowance_samples_v2_p204203");
    assert!(store.record_allowance_sample(&s, interval).await?);
    maintainer
        .detach_and_drop_partition_concurrently(table, &parts[0])
        .await?;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
            .bind(&parts[0])
            .fetch_one(db.pool().primary())
            .await?
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn skip_locked_backoff_takeover_and_fencing() -> Result<()> {
    let (db, store) = setup().await?;
    let now = Utc::now();
    let ttl = TimeDelta::minutes(10);
    for id in ["a", "b", "c"] {
        assert!(
            store
                .save_latest_allowance(&Latest {
                    provider_id: id.into(),
                    account_identity: "acct".into(),
                    snapshot: json!({}),
                    sampled_at: now,
                    next_refresh_at: now,
                    backoff_until: (id == "c").then_some(now + ttl),
                    lease_owner: None,
                    lease_until: None,
                })
                .await?
        );
    }
    let pool = db.pool().primary();
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT FROM provider_allowance_latest WHERE provider_id='a' FOR UPDATE")
        .execute(&mut *gate)
        .await?;
    let first = store.claim_allowance_refreshes("one", ttl, 5).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].provider_id, "b");
    gate.rollback().await?;
    let second = store.claim_allowance_refreshes("two", ttl, 5).await?;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].provider_id, "a");
    assert!(
        store
            .claim_allowance_refreshes("one", ttl, 5)
            .await?
            .is_empty()
    );
    sqlx::query("UPDATE provider_allowance_latest SET lease_until=now()-interval '1 minute' WHERE provider_id='b'").execute(pool).await?;
    let expired = store.latest_allowance("b").await?.context("expired")?;
    assert!(!store.save_latest_allowance(&expired).await?);
    let mut claimed = store.claim_allowance_refreshes("two", ttl, 5).await?;
    assert_eq!(claimed.len(), 1);
    let row = &mut claimed[0];
    assert_eq!(row.provider_id, "b");
    assert_eq!(row.lease_owner.as_deref(), Some("two"));
    assert!(!store.save_latest_allowance(&first[0]).await?);
    row.snapshot = json!({"ok":true});
    row.next_refresh_at = now + ttl;
    assert!(store.save_latest_allowance(row).await?);
    let saved = store
        .latest_allowance("b")
        .await?
        .context("missing latest")?;
    assert_eq!(saved.snapshot, row.snapshot);
    assert_eq!(saved.lease_until, None);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn concurrent_claims_and_manual_refresh_fences() -> Result<()> {
    let (db, store) = setup().await?;
    let now = Utc::now();
    let ttl = TimeDelta::minutes(10);
    let mut manual = Latest {
        provider_id: "a".into(),
        account_identity: "acct".into(),
        snapshot: json!({}),
        sampled_at: now,
        next_refresh_at: now,
        backoff_until: None,
        lease_owner: None,
        lease_until: None,
    };
    for id in ["a", "b"] {
        manual.provider_id = id.into();
        assert!(store.save_latest_allowance(&manual).await?);
    }
    let (first, second) = tokio::join!(
        store.claim_allowance_refreshes("one", ttl, 1),
        store.claim_allowance_refreshes("two", ttl, 1)
    );
    let (mut first, second) = (first?, second?);
    assert_eq!((first.len(), second.len()), (1, 1));
    let row = &mut first[0];
    assert_ne!(row.provider_id, second[0].provider_id);
    manual.provider_id.clone_from(&row.provider_id);
    assert!(!store.save_latest_allowance(&manual).await?);
    row.sampled_at -= TimeDelta::seconds(1);
    assert!(!store.save_latest_allowance(row).await?);
    manual.lease_owner = row.lease_owner.clone();
    assert!(
        matches!(store.save_latest_allowance(&manual).await,Err(DbError::Other(m)) if m=="invalid refresh lease")
    );
    manual.lease_owner = None;
    manual.lease_until = row.lease_until;
    assert!(
        matches!(store.save_latest_allowance(&manual).await,Err(DbError::Other(m)) if m=="invalid refresh lease")
    );
    manual.lease_until = None;
    sqlx::query("UPDATE provider_allowance_latest SET lease_until=now() WHERE provider_id=$1")
        .bind(&manual.provider_id)
        .execute(db.pool().primary())
        .await?;
    manual.snapshot = json!({"manual":true});
    assert!(store.save_latest_allowance(&manual).await?);
    let saved = store
        .latest_allowance(&manual.provider_id)
        .await?
        .context("manual")?;
    assert_eq!(saved.snapshot, manual.snapshot);
    assert_eq!((saved.lease_owner, saved.lease_until), (None, None));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn reset_rejects_blank_and_replays_concurrent_same_id() -> Result<()> {
    let (db, store) = setup().await?;
    for request in ["", "   ", "\t\n"] {
        assert!(
            matches!(store.begin_allowance_reset("a",request).await,Err(DbError::Other(m)) if m=="invalid reset request_id")
        );
    }
    let error = sqlx::query(
        "INSERT INTO provider_allowance_reset_requests(provider_id,request_id) VALUES ('a','   ')",
    )
    .execute(db.pool().primary())
    .await
    .unwrap_err();
    assert!(matches!(
        map_sqlx_error(error),
        DbError::CheckViolation { .. }
    ));
    let (one, two) = tokio::join!(
        store.begin_allowance_reset("a", "same"),
        store.begin_allowance_reset("a", "same")
    );
    assert!(
        matches!((one?,two?), (ResetGrant::Granted,ResetGrant::Replay(r)) | (ResetGrant::Replay(r),ResetGrant::Granted) if r.status=="in_flight")
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn reset_concurrent_grants_replay_and_terminal_transitions() -> Result<()> {
    let (db, store) = setup().await?;
    let (one, two) = tokio::join!(
        store.begin_allowance_reset("a", "1"),
        store.begin_allowance_reset("a", "2")
    );
    let (winner, other, err) = match (one, two) {
        (Ok(ResetGrant::Granted), Err(e)) => ("1", "2", e),
        (Err(e), Ok(ResetGrant::Granted)) => ("2", "1", e),
        results => panic!("unexpected grants: {results:?}"),
    };
    assert!(
        matches!(err,DbError::UniqueViolation{constraint:Some(c),..} if c=="uq_allowance_reset_in_flight")
    );
    assert!(
        matches!(store.begin_allowance_reset("a",winner).await?,ResetGrant::Replay(r) if r.status=="in_flight")
    );
    assert!(
        store
            .finish_allowance_reset("a", winner, ResetOutcome::Succeeded(json!(1)))
            .await?
    );
    assert!(
        !store
            .finish_allowance_reset("a", winner, ResetOutcome::Failed(json!(2)))
            .await?
    );
    assert_eq!(
        store.begin_allowance_reset("a", other).await?,
        ResetGrant::Granted
    );
    assert!(
        matches!(store.begin_allowance_reset("a",winner).await?,ResetGrant::Replay(r) if r.status=="succeeded" && r.result==Some(json!(1)))
    );
    assert!(
        store
            .finish_allowance_reset("a", other, ResetOutcome::Failed(json!(2)))
            .await?
    );
    assert!(
        matches!(store.begin_allowance_reset("a",other).await?,ResetGrant::Replay(r) if r.status=="failed" && r.result==Some(json!(2)))
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn durable_reset_baseline_across_sessions() -> Result<()> {
    let (db, store) = setup().await?;
    let s = sample();
    let mut row = ResetBaseline {
        provider_id: s.provider_id,
        account_identity: s.account_identity,
        snapshot: json!({"daily":1}),
        remaining_value: s.remaining_value,
        sampled_at: s.sampled_at,
        expires_at: s.sampled_at + TimeDelta::hours(1),
    };
    assert!(store.save_reset_baseline(&row).await?);
    let pool = DbPool::connect(db.pool().config().clone().with_max_connections(1)).await?;
    sqlx::query("SET TIME ZONE 'Asia/Shanghai'")
        .execute(pool.primary())
        .await?;
    let restarted = Pg18DomainStore::new(pool.clone());
    assert_eq!(
        restarted.reset_baseline("a", "acct").await?.as_ref(),
        Some(&row)
    );
    assert!(restarted.reset_baseline("a", "other").await?.is_none());
    row.sampled_at += TimeDelta::seconds(10);
    assert!(restarted.save_reset_baseline(&row).await?);
    pool.close().await;
    assert_eq!(
        store.reset_baseline("a", "acct").await?.as_ref(),
        Some(&row)
    );
    row.sampled_at -= TimeDelta::seconds(10);
    assert!(!store.save_reset_baseline(&row).await?);
    assert!(!store.delete_reset_baseline(&row).await?);
    row.sampled_at += TimeDelta::seconds(10);
    assert!(store.delete_reset_baseline(&row).await?);
    assert!(store.reset_baseline("a", "acct").await?.is_none());
    row.sampled_at -= TimeDelta::hours(2);
    row.expires_at = row.sampled_at;
    assert!(matches!(
        store.save_reset_baseline(&row).await,
        Err(DbError::CheckViolation { .. })
    ));
    row.expires_at += TimeDelta::hours(1);
    assert!(store.save_reset_baseline(&row).await?);
    assert!(store.reset_baseline("a", "acct").await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn batch_guards_and_existing_hold_and_suspension_contracts() -> Result<()> {
    let (db, store) = setup().await?;
    let providers = store.providers();
    let pool = db.pool().primary();
    assert!(providers.list_guarded_allowance_keys(&[]).await?.is_empty());
    sqlx::query("UPDATE providers SET guarded_allowance_keys=ARRAY['z','a','z'] WHERE id='a'")
        .execute(pool)
        .await?;
    providers
        .replace_guarded_allowance_keys("b", &["daily".into()])
        .await?;
    let keys = providers
        .list_guarded_allowance_keys(&["a", "missing", "a", "b", "c"].map(String::from))
        .await?;
    assert_eq!(keys.len(), 2);
    assert_eq!(keys["a"], ["a", "z"]);
    assert_eq!(keys["b"], ["daily"]);
    let evidence = ProviderAccountHoldEvidence {
        provider_revision: 0,
        oauth_connection_id: None,
        started_at_micros: 101,
        reason: stravia_vendor_sdk::AccountHoldReason::AppealRequired,
        source_operation: "test".into(),
        account_label: None,
        action_url: None,
        learn_more_url: None,
    };
    assert!(providers.record_account_hold("a", &evidence).await?);
    assert!(providers.clear_account_hold("a", 102).await?);
    assert!(!providers.record_account_hold("a", &evidence).await?);
    let window =
        "INSERT INTO provider_allowance_suspensions(provider_id,evidence_at,effective_range)
                  VALUES ('a',now(),tstzrange($1,$1::timestamptz+interval '1 hour','[)'))";
    let now = Utc::now();
    for at in [now, now + TimeDelta::hours(1)] {
        sqlx::query(window).bind(at).execute(pool).await?;
    }
    let conflict = sqlx::query(window)
        .bind(now + TimeDelta::minutes(30))
        .execute(pool)
        .await
        .unwrap_err();
    assert_eq!(
        conflict
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("23P01")
    );
    assert!(
        matches!(map_sqlx_error(conflict),DbError::ExclusionViolation{constraint:Some(c),..} if c=="uq_provider_allowance_suspensions_window")
    );
    db.cleanup().await
}
