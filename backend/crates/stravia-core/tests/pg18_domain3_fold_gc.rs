use anyhow::Context;
use chrono::{TimeDelta, Utc};
use serde_json::json;
use std::time::Duration;
use stravia_core::storage::pg18::{
    Pg18DomainStore,
    artifact_derivatives::Derivative,
    native_compactions::{ConfirmationClaim, NativeState, NewCompaction},
    turn_nodes::{NewTurn, Prefix, Projection},
};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_runtime_contract::principal::PrincipalScope;
use tokio::sync::Barrier;

fn scope(tenant: &str) -> PrincipalScope {
    PrincipalScope::new(tenant, "context", None).expect("non-empty scope")
}

async fn setup() -> anyhow::Result<(Pg18V2TestDb, Pg18DomainStore)> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    Ok((db, store))
}

async fn checkpoints(db: &Pg18V2TestDb, p: &PrincipalScope) -> anyhow::Result<()> {
    let pool = db.pool().primary();
    sqlx::query(
        "INSERT INTO vendor_atomic_leases VALUES($1,'line','lease',now()+interval '1 hour')",
    )
    .bind(p.canonical_storage_key())
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at)
        SELECT $1,id,'line','lease',now() FROM unnest(ARRAY['a','b']) AS id")
        .bind(p.canonical_storage_key()).execute(pool).await?;
    Ok(())
}

fn turn<'a>(id: &'a str, parent: Option<&'a str>) -> NewTurn<'a> {
    NewTurn {
        id,
        kind: "response",
        parent,
        payload_version: 1,
        payload: b"frame",
        prefix: None,
        checkpoint: None,
        collect_after: Utc::now() + TimeDelta::hours(1),
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn expired_history_day_rolls_back_then_releases_only_exclusive_content() -> anyhow::Result<()>
{
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    let maintainer = db.pool().partition_maintainer();
    let today = Utc::now().date_naive();
    let day = today.pred_opt().unwrap();
    let cutoff = today.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let ids: Vec<i64> = sqlx::query_scalar("WITH s AS (INSERT INTO content_scopes(principal) VALUES('api-key:reader') RETURNING id)
        INSERT INTO contents(scope_id,digest,format,raw_len,body) SELECT id,sha256(body),0,1,body FROM s CROSS JOIN unnest(ARRAY['a'::bytea,'b'::bytea]) AS body RETURNING id")
        .fetch_all(pool).await?;
    for (date, id, refs) in [(day, "old", &ids[..]), (today, "shared", &ids[1..])] {
        sqlx::query("INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES ($1,$2,'reader',$2,$2,'route','completed',$1::date,$1::date)")
            .bind(date).bind(id).execute(pool).await?;
        sqlx::query("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind,content_ids) VALUES($1,$2,$1::date,'meta',$3)")
            .bind(date).bind(id).bind(refs).execute(pool).await?;
    }
    stravia_core::content_store::postgres::wait_for_fixture_watermark(&sqlx::PgPool::from_native(
        pool.clone(),
    ))
    .await?;
    let drop_day = || maintainer.drop_history_day(day, cutoff, Duration::from_secs(1));
    let mut busy = pool.begin().await?;
    sqlx::query("SELECT id FROM inference_run_observations LIMIT 1")
        .execute(&mut *busy)
        .await?;
    assert!(drop_day().await.is_err());
    busy.rollback().await?;
    // 叶表故障时，分区删除与脏作用域登记必须一起回滚。
    let events = format!("observation_events_p{}", day.format("%Y%m%d"));
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE VIEW pin_events AS SELECT sequence FROM {events}"
    )))
    .execute(pool)
    .await?;
    assert!(drop_day().await.is_err());
    sqlx::query("DROP VIEW pin_events").execute(pool).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT sum(cardinality(content_ids))::bigint FROM observation_events"
        )
        .fetch_one(pool)
        .await?,
        3
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM contents WHERE gc_candidate_at IS NOT NULL"
        )
        .fetch_one(pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM content_gc_dirty_scopes")
            .fetch_one(pool)
            .await?,
        0
    );
    let mut reader = pool.begin().await?;
    sqlx::query("SELECT 1 FROM contents LIMIT 1")
        .execute(&mut *reader)
        .await?;
    assert_eq!(drop_day().await?, Some((vec!["old".into()], 0)));
    reader.rollback().await?;
    assert_eq!(sqlx::query_scalar::<_,String>("SELECT s.principal FROM content_gc_dirty_scopes d JOIN content_scopes s ON s.id=d.scope_id").fetch_one(pool).await?,"api-key:reader");
    assert!(drop_day().await?.is_none());
    let stats = store.collect_domain3(10, Duration::ZERO).await?;
    // 掉日只标脏 scope；共享正文在初筛已被排除，不再进入旧候选救活计数。
    assert_eq!((stats.deleted, stats.referenced), (1, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT id FROM contents")
            .fetch_all(pool)
            .await?,
        &ids[1..]
    );
    db.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn immutable_turn_branches_prefix_checkpoint_and_retention() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    let p = scope("owner");
    checkpoints(&db, &p).await?;
    let storage: Vec<String>=sqlx::query_scalar("SELECT attstorage::text FROM pg_attribute WHERE
        (attrelid,attname) IN (('turn_nodes'::regclass,'payload'),('contents'::regclass,'body'),('history_markers'::regclass,'segment_payload'))")
        .fetch_all(pool).await?;
    assert_eq!(storage, ["e", "e", "e"]);
    let bytes = vec![3; 65536];
    let root = NewTurn {
        payload: &bytes,
        prefix: Some(Prefix {
            namespace: "ns",
            fingerprint: "fp",
            items: 2,
            completed_at: Utc::now(),
            projection: Some(Projection {
                version: 1,
                controls: "ctrl",
                context: "ctx",
            }),
        }),
        ..turn("root", None)
    };
    let barrier = Barrier::new(2);
    let append = async |node: &NewTurn<'_>| {
        barrier.wait().await;
        store.append_turn(&p, node).await
    };
    let (left, right) = tokio::try_join!(append(&root), append(&root))?;
    assert_eq!(left.0, right.0);
    assert_ne!(left.1, right.1);
    assert_eq!(
        store.turn(&p, "root").await?.context("root")?.payload,
        bytes
    );
    assert!(store.turn(&scope("other"), "root").await?.is_none());
    assert_eq!(
        store.prefix_turns(&p, "response", "ns", "fp", 2).await?,
        ["root"]
    );
    assert!(
        store
            .prefix_turns(&p, "response", "ns", "fp", 1)
            .await?
            .is_empty()
    );
    assert!(
        store
            .prefix_turns(&scope("other"), "response", "ns", "fp", 2)
            .await?
            .is_empty()
    );
    let conflict = store
        .append_turn(&p, &turn("root", None))
        .await
        .unwrap_err();
    assert_eq!(conflict.to_string(), "turn id conflict");
    let a = turn("a", Some("root"));
    let b = turn("b", Some("root"));
    let (a, b) = tokio::try_join!(append(&a), append(&b))?;
    assert!(a.1 && b.1 && a.0 != b.0);
    assert_eq!(
        store.turn(&p, "a").await?.context("child")?.parent_pk,
        Some(left.0)
    );
    let version = async || {
        sqlx::query_scalar::<_, String>("SELECT xmin::text FROM turn_nodes WHERE id='root'")
            .fetch_one(pool)
            .await
    };
    let before = version().await?;
    assert!(!store.cas_turn_checkpoint(&p, "root", None, None).await?);
    assert_eq!(version().await?, before);
    let cas = async |id: &str| {
        barrier.wait().await;
        store.cas_turn_checkpoint(&p, "root", None, Some(id)).await
    };
    let (a, b) = tokio::try_join!(cas("a"), cas("b"))?;
    assert_ne!(a, b);
    assert_eq!(
        store
            .turn(&p, "root")
            .await?
            .context("root")?
            .atomic_checkpoint_id
            .as_deref(),
        Some(if a { "a" } else { "b" })
    );
    sqlx::query("DELETE FROM vendor_atomic_checkpoints")
        .execute(pool)
        .await?;
    assert!(
        store
            .turn(&p, "root")
            .await?
            .context("root")?
            .atomic_checkpoint_id
            .is_none()
    );
    let missing = store
        .cas_turn_checkpoint(&p, "root", None, Some("a"))
        .await
        .unwrap_err();
    assert_eq!(missing.to_string(), "atomic checkpoint unavailable");
    assert!(store.retain_turn_until(&p, "root", Utc::now()).await?);
    assert!(!store.retire_turn(&p, "root", Duration::ZERO).await?);
    assert_eq!(
        store.collect_domain3(10, Duration::ZERO).await?.referenced,
        1
    );
    assert!(!store.append_turn(&p, &root).await?.1);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT gc_candidate_at IS NULL FROM turn_nodes WHERE id='root'"
        )
        .fetch_one(pool)
        .await?
    );
    for id in ["a", "b"] {
        assert!(store.retain_turn_until(&p, id, Utc::now()).await?);
        assert!(store.retire_turn(&p, id, Duration::ZERO).await?);
        assert!(store.turn(&p, id).await?.is_none());
    }
    let rejected = store
        .append_turn(&p, &turn("c", Some("a")))
        .await
        .unwrap_err();
    assert_eq!(rejected.to_string(), "turn parent unavailable");
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 2);
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 1);
    assert!(store.turn(&p, "root").await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn compaction_atomic_confirmation_and_source_release() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    checkpoints(&db, &p).await?;
    store.append_turn(&p, &turn("generation", None)).await?;
    let record = NewCompaction {
        id: "record",
        generation: Some("generation"),
        operation: "operation",
        sources: &[],
        payload: &json!({"item":42}),
        pending_until: Utc::now() + TimeDelta::hours(1),
        checkpoint: Some("a"),
        states: &[NativeState {
            identity: Some("identity"),
            fingerprint: "fp",
            payload: &json!([1]),
        }],
    };
    store.insert_compaction(&p, &record).await?;
    assert_eq!(
        store.match_compactions(&p, "fp", None).await?,
        [(json!({"item":42}), json!([1]))]
    );
    assert_eq!(
        store
            .match_compactions(&p, "other", Some("identity"))
            .await?
            .len(),
        1
    );
    assert!(
        store
            .match_compactions(&scope("other"), "fp", None)
            .await?
            .is_empty()
    );
    let before = store.compaction(&p, "record").await?.context("pending")?;
    assert_eq!(before.atomic_checkpoint_id.as_deref(), Some("a"));
    let fk = sqlx::query("DELETE FROM vendor_atomic_checkpoints WHERE checkpoint_id='a'")
        .execute(db.pool().primary())
        .await
        .unwrap_err();
    assert!(matches!(
        fk.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23001" | "23503")
    ));
    let mut reader = db.pool().primary().begin().await?;
    sqlx::query("SELECT id FROM native_compactions WHERE id='record' FOR KEY SHARE")
        .fetch_one(&mut *reader)
        .await?;
    let barrier = Barrier::new(2);
    let claim = async || {
        barrier.wait().await;
        store.claim_confirmation(&p, "record").await
    };
    let (a, b) = tokio::try_join!(claim(), claim())?;
    reader.commit().await?;
    let winner = match (a, b) {
        (ConfirmationClaim::Claimed(winner), ConfirmationClaim::Busy)
        | (ConfirmationClaim::Busy, ConfirmationClaim::Claimed(winner)) => winner,
        _ => anyhow::bail!("expected one winner and one busy claim"),
    };
    winner.fail().await?;
    assert!(matches!(
        store.claim_confirmation(&scope("other"), "record").await?,
        ConfirmationClaim::Unavailable
    ));
    assert!(matches!(
        store.claim_confirmation(&p, "missing").await?,
        ConfirmationClaim::Unavailable
    ));
    assert_eq!(
        store
            .compaction(&p, "record")
            .await?
            .context("pending")?
            .pending_until,
        before.pending_until
    );
    let ConfirmationClaim::Claimed(retry) = store.claim_confirmation(&p, "record").await? else {
        anyhow::bail!("expected retry claim");
    };
    let confirmed = retry.complete(Utc::now()).await?;
    assert!(matches!(
        store.claim_confirmation(&p, "record").await?,
        ConfirmationClaim::AlreadyConfirmed
    ));
    let after = store.compaction(&p, "record").await?.context("confirmed")?;
    assert_eq!(
        (after.pending_until, after.confirmed_at),
        (None, Some(confirmed))
    );
    store
        .retain_turn_until(&p, "generation", Utc::now())
        .await?;
    let stats = store.collect_domain3(10, Duration::ZERO).await?;
    assert_eq!((stats.referenced, stats.deleted), (1, 1));
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 1);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn derivatives_are_scoped_and_follow_live_artifacts() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    let p = scope("owner");
    sqlx::query("INSERT INTO artifacts(id,principal,mime_type,size,backend_key,state,expires_at)
        SELECT id,$1,'application/octet-stream',1,id,CASE WHEN id='staged' THEN 'staging' ELSE 'ready' END,now()+interval '1 hour'
        FROM unnest(ARRAY['src','media','text','staged']) AS id").bind(p.canonical_storage_key()).execute(pool).await?;
    let media = Derivative::Media {
        profile: r#"["route","params"]"#,
    };
    let audio = Derivative::AudioTranscript {
        route: "route",
        params_hash: "params",
    };
    let invalid = store
        .publish_derivative(&p, "staged", media, "media", None)
        .await
        .unwrap_err();
    assert_eq!(invalid.to_string(), "live artifacts required");
    let same = store
        .publish_derivative(&p, "src", audio, "src", None)
        .await
        .unwrap_err();
    assert_eq!(same.to_string(), "live artifacts required");
    assert!(
        store
            .publish_derivative(&p, "src", media, "media", None)
            .await?
    );
    assert!(
        !store
            .publish_derivative(&p, "src", media, "text", None)
            .await?
    );
    assert!(
        store
            .publish_derivative(&p, "src", audio, "text", Some(31))
            .await?
    );
    assert!(
        store
            .derivative(&scope("other"), "src", media)
            .await?
            .is_none()
    );
    assert_eq!(
        store
            .derivative(&p, "src", media)
            .await?
            .context("media")?
            .derivative_artifact_id,
        "media"
    );
    assert!(
        !store
            .invalidate_derivative(&p, "src", media, "text")
            .await?
    );
    assert!(
        store
            .invalidate_derivative(&p, "src", media, "media")
            .await?
    );
    assert!(store.derivative(&p, "src", media).await?.is_none());
    assert_eq!(
        store
            .derivative(&p, "src", audio)
            .await?
            .context("transcript")?
            .audio_duration_ms,
        Some(31)
    );
    let alternate = Derivative::AudioTranscript {
        route: "second",
        params_hash: "params",
    };
    assert!(
        store
            .publish_derivative(&p, "src", alternate, "media", Some(55))
            .await?
    );
    let latest = store
        .find_latest_for_source(&p, "src")
        .await?
        .context("latest transcript")?;
    assert_eq!(
        (latest.stt_route_id.as_deref(), latest.audio_duration_ms),
        (Some("second"), Some(55))
    );
    assert!(
        store
            .find_latest_for_source(&scope("other"), "src")
            .await?
            .is_none()
    );
    sqlx::query("UPDATE artifacts SET expires_at=now() WHERE id='media'")
        .execute(pool)
        .await?;
    assert_eq!(
        store
            .find_latest_for_source(&p, "src")
            .await?
            .context("previous live transcript")?
            .audio_duration_ms,
        Some(31)
    );
    sqlx::query("DELETE FROM artifacts WHERE id='src'")
        .execute(pool)
        .await?;
    assert!(store.derivative(&p, "src", audio).await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn gc_workers_skip_locked_recheck_references_and_isolate_fk_errors() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    let p = scope("owner");
    let (node, _) = store.append_turn(&p, &turn("holder", None)).await?;
    sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body)
        SELECT s.id,sha256(i::text::bytea),0,0,''::bytea FROM content_scopes s CROSS JOIN generate_series(1,33) i
        WHERE s.principal=$1").bind(p.canonical_storage_key()).execute(pool).await?;
    sqlx::query("INSERT INTO content_gc_dirty_scopes(scope_id) SELECT id FROM content_scopes")
        .execute(pool)
        .await?;
    stravia_core::content_store::postgres::wait_for_fixture_watermark(&sqlx::PgPool::from_native(
        pool.clone(),
    ))
    .await?;
    let mut writer = pool.begin().await?;
    let pinned: i64 = sqlx::query_scalar(
        "WITH locked AS (SELECT id FROM contents WHERE gc_candidate_at IS NULL ORDER BY id LIMIT 1 FOR KEY SHARE)
         UPDATE turn_nodes SET content_ids=ARRAY(SELECT id FROM locked),created_xid=pg_current_xact_id() WHERE node_pk=$1 RETURNING content_ids[1]",
    )
    .bind(node)
    .fetch_one(&mut *writer)
    .await?;
    // 数组不再有外键，写方的显式键共享锁必须使两个领取者都跳过这一行。
    let barrier = Barrier::new(2);
    let worker = async || {
        barrier.wait().await;
        store.collect_domain3(16, Duration::ZERO).await
    };
    let (a, b) = tokio::try_join!(worker(), worker())?;
    assert_eq!(
        (a.claimed, a.deleted, b.claimed, b.deleted),
        (16, 16, 16, 16)
    );
    writer.commit().await?;
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM content_gc_dirty_scopes")
            .fetch_one(pool)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_as::<_, (i64, bool)>("SELECT id,gc_candidate_at IS NULL FROM contents")
            .fetch_all(pool)
            .await?,
        [(pinned, true)]
    );
    sqlx::query(
        "CREATE TABLE test_pin(id bigint PRIMARY KEY REFERENCES contents(id) ON DELETE RESTRICT)",
    )
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO test_pin VALUES($1)")
        .bind(pinned)
        .execute(pool)
        .await?;
    store.retain_turn_until(&p, "holder", Utc::now()).await?;
    let blocked = store.collect_domain3(10, Duration::ZERO).await?;
    assert_eq!((blocked.deleted, blocked.blocked), (1, 1));
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    sqlx::query("DELETE FROM test_pin").execute(pool).await?;
    sqlx::query("UPDATE contents SET gc_candidate_at=now() WHERE id=$1")
        .bind(pinned)
        .execute(pool)
        .await?;
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 1);
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn gc_pending_and_renewed_rows_keep_their_retention_floor() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO history_markers(reference,principal,kind,activity,pending_until,segment_payload,gc_candidate_at,created_at,updated_at)
        VALUES('ref','owner','thinking','activity',now()+interval '1 day','',now(),now(),now())").execute(pool).await?;
    sqlx::query("INSERT INTO reversible_redaction_mappings(reference,principal,secret,published_at,created_at,last_detected_at,gc_candidate_at)
        VALUES('map','owner','',now(),now(),now()-interval '90 minutes',now())").execute(pool).await?;
    let stats = store.collect_domain3(10, Duration::from_secs(3600)).await?;
    assert_eq!((stats.claimed, stats.deferred), (2, 2));
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    sqlx::query("UPDATE history_markers SET pending_until=now(),gc_candidate_at=now()")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE reversible_redaction_mappings SET last_detected_at=now()-interval '121 minutes',gc_candidate_at=now()")
        .execute(pool)
        .await?;
    assert_eq!(
        store
            .collect_domain3(10, Duration::from_secs(3600))
            .await?
            .deleted,
        2
    );
    sqlx::query("INSERT INTO reversible_redaction_mappings(reference,principal,secret,published_at,created_at,last_detected_at,gc_candidate_at)
        VALUES('published','owner','',now(),now(),now()-interval '121 minutes',NULL)").execute(pool).await?;
    assert_eq!(
        store
            .collect_domain3(10, Duration::from_secs(3600))
            .await?
            .deleted,
        1
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn retirement_survives_policy_change_and_prunes_scope() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    store.append_turn(&p, &turn("old", None)).await?;
    store.retain_turn_until(&p, "old", Utc::now()).await?;
    assert!(
        !store
            .retire_turn(&p, "old", Duration::from_secs(3600))
            .await?
    );
    assert!(store.retire_turn(&p, "old", Duration::ZERO).await?);
    assert_eq!(
        store
            .collect_domain3(10, Duration::from_secs(3600))
            .await?
            .deleted,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM content_scopes")
            .fetch_one(db.pool().primary())
            .await?,
        0
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn release_is_compatible_with_fk_readers_and_respects_parent_floor() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    let pool = db.pool().primary();
    store.append_turn(&p, &turn("parent", None)).await?;
    let (child, _) = store
        .append_turn(&p, &turn("child", Some("parent")))
        .await?;
    store
        .retain_turn_until(&p, "parent", Utc::now() + TimeDelta::days(30))
        .await?;
    store.retain_turn_until(&p, "child", Utc::now()).await?;
    sqlx::query("WITH body AS (INSERT INTO contents(scope_id,digest,format,raw_len,body)
        SELECT scope_id,sha256(''::bytea),0,0,'' FROM turn_nodes WHERE node_pk=$1 RETURNING scope_id,id)
        UPDATE turn_nodes SET content_ids=ARRAY(SELECT id FROM body),created_xid=pg_current_xact_id() WHERE node_pk=$1").bind(child).execute(pool).await?;
    stravia_core::content_store::postgres::wait_for_fixture_watermark(&sqlx::PgPool::from_native(
        pool.clone(),
    ))
    .await?;
    let mut reader = pool.begin().await?;
    sqlx::query("SELECT id FROM turn_nodes WHERE id='parent' FOR KEY SHARE")
        .fetch_one(&mut *reader)
        .await?;
    sqlx::query("SELECT id FROM contents FOR KEY SHARE")
        .fetch_one(&mut *reader)
        .await?;
    let stats = store.collect_domain3(10, Duration::ZERO).await?;
    assert_eq!((stats.deleted, stats.blocked), (1, 0));
    reader.commit().await?;
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 1);
    assert!(store.turn(&p, "parent").await?.is_some());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn deferred_fk_rolls_back_only_pinned_external_key() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let pool = db.pool().primary();
    sqlx::query(
        "CREATE TABLE delayed_pin(id bigint REFERENCES contents(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .execute(pool)
    .await?;
    sqlx::query("WITH s AS (INSERT INTO content_scopes(principal) VALUES('owner') RETURNING id)
        INSERT INTO contents(scope_id,digest,format,raw_len,storage_kind,external_key,gc_candidate_at)
        SELECT s.id,sha256(k::bytea),0,0,1,k,now() FROM s CROSS JOIN unnest(ARRAY['held','free']) k").execute(pool).await?;
    stravia_core::content_store::postgres::wait_for_fixture_watermark(&sqlx::PgPool::from_native(
        pool.clone(),
    ))
    .await?;
    sqlx::query("INSERT INTO delayed_pin SELECT id FROM contents WHERE external_key='held'")
        .execute(pool)
        .await?;
    let stats = store.collect_domain3(10, Duration::ZERO).await?;
    assert_eq!((stats.deleted, stats.blocked), (1, 1));
    assert_eq!(stats.external_keys, ["free"]);
    assert!(stats.made_progress());
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    sqlx::query("UPDATE contents SET gc_candidate_at=now()")
        .execute(pool)
        .await?;
    let pinned = store.collect_domain3(10, Duration::ZERO).await?;
    assert_eq!(pinned.blocked, 1);
    assert!(!pinned.made_progress());
    assert!(pinned.external_keys.is_empty());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn media_keep_original_and_expired_slot_replacement() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO artifacts(id,principal,mime_type,size,backend_key,state,expires_at)
        SELECT id,$1,'image/png',1,id,'ready',now()+interval '1 hour' FROM unnest(ARRAY['src','old','new','other']) id")
        .bind(p.canonical_storage_key()).execute(pool).await?;
    let media = Derivative::Media { profile: "resize" };
    assert!(
        store
            .publish_derivative(&p, "src", media, "old", None)
            .await?
    );
    sqlx::query("UPDATE artifacts SET expires_at=now() WHERE id='old'")
        .execute(pool)
        .await?;
    assert!(store.derivative(&p, "src", media).await?.is_none());
    let barrier = Barrier::new(2);
    let publish = async |target: &str| {
        barrier.wait().await;
        store
            .publish_derivative(&p, "src", media, target, None)
            .await
    };
    let (a, b) = tokio::try_join!(publish("new"), publish("other"))?;
    assert_ne!(a, b);
    assert_eq!(
        store
            .derivative(&p, "src", media)
            .await?
            .context("winner")?
            .derivative_artifact_id,
        if a { "new" } else { "other" }
    );
    let keep = Derivative::Media { profile: "keep" };
    assert!(
        store
            .publish_derivative(&p, "src", keep, "src", None)
            .await?
    );
    assert_eq!(
        store
            .derivative(&p, "src", keep)
            .await?
            .context("original")?
            .derivative_artifact_id,
        "src"
    );
    assert!(store.invalidate_derivative(&p, "src", keep, "src").await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM artifacts")
            .fetch_one(pool)
            .await?,
        4
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn retire_and_append_serialize_and_scope_creation_survives_pruning() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    let barrier = Barrier::new(2);
    store.append_turn(&p, &turn("parent", None)).await?;
    store.retain_turn_until(&p, "parent", Utc::now()).await?;
    let (retired, appended) = tokio::join!(
        async {
            barrier.wait().await;
            store.retire_turn(&p, "parent", Duration::ZERO).await
        },
        async {
            barrier.wait().await;
            store.append_turn(&p, &turn("child", Some("parent"))).await
        }
    );
    if retired? {
        assert_eq!(appended.unwrap_err().to_string(), "turn parent unavailable");
    } else {
        assert!(appended?.1);
        assert!(store.turn(&p, "parent").await?.is_some());
    }
    let other = scope("other");
    store.append_turn(&other, &turn("old", None)).await?;
    store.retain_turn_until(&other, "old", Utc::now()).await?;
    let (gc, new) = tokio::try_join!(
        async {
            barrier.wait().await;
            store.collect_domain3(10, Duration::ZERO).await
        },
        async {
            barrier.wait().await;
            store.append_turn(&other, &turn("new", None)).await
        }
    )?;
    assert!(gc.deleted >= 1 && new.1);
    assert!(store.turn(&other, "new").await?.is_some());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn compaction_multiple_sources_and_state_identity() -> anyhow::Result<()> {
    let (db, store) = setup().await?;
    let p = scope("owner");
    let base = NewCompaction {
        id: "first",
        generation: None,
        operation: "op",
        sources: &[],
        payload: &json!(1),
        pending_until: Utc::now(),
        checkpoint: None,
        states: &[],
    };
    store.insert_compaction(&p, &base).await?;
    store
        .insert_compaction(
            &p,
            &NewCompaction {
                id: "second",
                ..base
            },
        )
        .await?;
    let states = [
        NativeState {
            identity: None,
            fingerprint: "f1",
            payload: &json!(2),
        },
        NativeState {
            identity: Some("i"),
            fingerprint: "f2",
            payload: &json!(3),
        },
    ];
    let duplicate = store
        .insert_compaction(
            &p,
            &NewCompaction {
                id: "combined",
                states: &[
                    NativeState {
                        identity: None,
                        fingerprint: "f1",
                        payload: &json!(1),
                    },
                    NativeState {
                        identity: Some("x"),
                        fingerprint: "f1",
                        payload: &json!(2),
                    },
                ],
                ..base
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        duplicate
            .downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .as_deref(),
        Some("23505")
    );
    assert!(store.compaction(&p, "combined").await?.is_none());
    store
        .insert_compaction(
            &p,
            &NewCompaction {
                id: "combined",
                states: &states,
                sources: &["first", "second"],
                pending_until: Utc::now() + TimeDelta::hours(1),
                ..base
            },
        )
        .await?;
    assert_eq!(
        store.match_compactions(&p, "f1", None).await?,
        [(json!(1), json!(2))]
    );
    assert_eq!(
        store.match_compactions(&p, "absent", Some("i")).await?,
        [(json!(1), json!(3))]
    );
    assert_eq!(
        store.collect_domain3(10, Duration::ZERO).await?.referenced,
        2
    );
    let ConfirmationClaim::Claimed(claim) = store.claim_confirmation(&p, "combined").await? else {
        anyhow::bail!("pending record")
    };
    claim.complete(Utc::now()).await?;
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 1);
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 2);
    assert!(store.match_compactions(&p, "f1", None).await?.is_empty());
    db.cleanup().await
}
