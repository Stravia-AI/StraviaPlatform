use anyhow::Context;
use chrono::{TimeDelta, Utc};
use serde_json::json;
use std::time::Duration;
use stravia_core::{
    storage::pg18::{
        Pg18DomainStore,
        artifact_derivatives::Derivative,
        native_compactions::{NativeState, NewCompaction},
        turn_nodes::{NewTurn, Prefix, Projection},
    },
    test_support::Pg18V2TestDb,
};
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
    assert!(!store.retire_turn(&p, "root").await?);
    assert_eq!(
        store.collect_domain3(10, Duration::ZERO).await?.referenced,
        1
    );
    for id in ["a", "b"] {
        assert!(store.retain_turn_until(&p, id, Utc::now()).await?);
        assert!(store.retire_turn(&p, id).await?);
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
    let barrier = Barrier::new(2);
    let claim = async || {
        barrier.wait().await;
        store.claim_confirmation(&p, "record").await
    };
    let (a, b) = tokio::try_join!(claim(), claim())?;
    assert_ne!(a.is_some(), b.is_some());
    a.or(b).context("one winner")?.fail().await?;
    assert_eq!(
        store
            .compaction(&p, "record")
            .await?
            .context("pending")?
            .pending_until,
        before.pending_until
    );
    let confirmed = store
        .claim_confirmation(&p, "record")
        .await?
        .context("retry")?
        .complete(Utc::now())
        .await?;
    assert!(store.claim_confirmation(&p, "record").await?.is_none());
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
    assert_eq!(invalid.to_string(), "distinct live artifacts required");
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
    sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body,gc_candidate_at)
        SELECT s.id,sha256(i::text::bytea),0,0,''::bytea,now() FROM content_scopes s CROSS JOIN generate_series(1,33) i
        WHERE s.principal=$1").bind(p.canonical_storage_key()).execute(pool).await?;
    let mut writer = pool.begin().await?;
    let pinned: i64 = sqlx::query_scalar(
        "INSERT INTO turn_node_contents(node_pk,scope_id,ordinal,content_id)
        SELECT $1,scope_id,0,id FROM contents ORDER BY id LIMIT 1 RETURNING content_id",
    )
    .bind(node)
    .fetch_one(&mut *writer)
    .await?;
    // 写事务尚未提交，其 FK 键共享锁必须使两个领取者都跳过这一行。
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
    assert_eq!(
        store.collect_domain3(10, Duration::ZERO).await?.referenced,
        1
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
    sqlx::query("DELETE FROM test_pin").execute(pool).await?;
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
        VALUES('map','owner','',now(),now(),now(),now())").execute(pool).await?;
    let stats = store.collect_domain3(10, Duration::from_secs(3600)).await?;
    assert_eq!((stats.claimed, stats.deferred), (2, 2));
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.claimed, 0);
    sqlx::query("UPDATE history_markers SET pending_until=now(),gc_candidate_at=now()")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE reversible_redaction_mappings SET gc_candidate_at=now()")
        .execute(pool)
        .await?;
    assert_eq!(store.collect_domain3(10, Duration::ZERO).await?.deleted, 2);
    db.cleanup().await
}
