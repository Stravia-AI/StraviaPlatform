//! 独立 PG18 v2 模板库，不启用 Core test-support。
use serde_json::json;
use std::time::Duration;
use stravia_core::{
    plugin::{
        PluginInstallOrigin, PluginSource,
        marketplace::{CachedCatalog, PluginSourceSummary},
    },
    storage::{
        PromptAdmission,
        pg18::{Pg18DomainStore, plugins::*},
    },
};
use stravia_core_test_support::Pg18V2TestDb;
use tokio::sync::Barrier;

fn prompt(id: &str) -> PromptAdmission {
    PromptAdmission {
        id: id.into(),
        principal: "u".into(),
        parent_id: None,
        ordinal: 0,
        atomic_lineage_created: false,
        user_turn_index: None,
        dialogue_prompt_index: None,
        context_window_id: None,
        context_window_index: None,
        created_at_ms: 1001,
        conversation_id: "conv".into(),
        conversation_created_at_ms: 999,
        user_prompt_id: None,
        user_prompt_created_at_ms: None,
        logical_turn_id: "turn".into(),
        logical_turn_created_at_ms: 1000,
        history_count: 1,
        prefix_digest: "prefix".into(),
        controls_digest: "controls".into(),
    }
}
async fn timezone(db: &Pg18V2TestDb, zone: &str) -> anyhow::Result<()> {
    let pool = db.pool().primary();
    let mut connections = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        let mut conn = pool.acquire().await?;
        sqlx::query("SELECT set_config('TimeZone',$1,false)")
            .bind(zone)
            .execute(&mut *conn)
            .await?;
        connections.push(conn);
    }
    Ok(())
}
#[tokio::test]
#[ignore = "PG 18"]
async fn admissions_prefix_epoch_and_ee_pin() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let s = store.prompt_admissions();
    let pool = db.pool().primary();
    let pk: bool = sqlx::query_scalar(
        "SELECT c.relkind='r' AND pg_get_constraintdef(k.oid)='PRIMARY KEY (id)' FROM pg_class c \
         JOIN pg_constraint k ON k.conrelid=c.oid WHERE c.oid='prompt_admissions'::regclass AND \
         k.contype='p'",
    )
    .fetch_one(pool)
    .await?;
    assert!(pk);
    timezone(&db, "Asia/Shanghai").await?;
    let a = prompt("a");
    s.insert(&a).await?;
    timezone(&db, "UTC").await?;
    s.insert(&a).await?;
    assert_eq!(s.get("u", "a").await?.as_ref(), Some(&a));
    let mut child = prompt("child");
    child.parent_id = Some("a".into());
    child.created_at_ms = 1002;
    s.insert(&child).await?;
    let conflict = s
        .insert(&prompt("child"))
        .await
        .expect_err("different parent");
    assert_eq!(
        conflict.downcast_ref::<PluginError>(),
        Some(&PluginError::Conflict)
    );
    assert_eq!(
        s.find_prefixes(
            "u",
            "controls",
            &[(1, "prefix".into()), (1, "prefix".into())]
        )
        .await?,
        vec![a.clone(), child]
    );
    assert_eq!(s.prune_before(1002).await?, 0);
    assert_eq!(
        store.delete_admission("u", "a").await,
        Err(PluginError::Reference)
    );
    assert!(store.delete_admission("u", "child").await?);
    let mut tx = db.pool().begin_tx().await?;
    let view = db.pool().domain_views().prompt_admissions;
    assert!(
        !view
            .verify_and_pin_admission(&mut tx, "a", "u", "other")
            .await?
    );
    assert!(
        view.verify_and_pin_admission(&mut tx, "a", "u", "conv")
            .await?
    );
    let barrier = Barrier::new(2);
    let deleting = async {
        barrier.wait().await;
        store.delete_admission("u", "a").await
    };
    let release = async {
        barrier.wait().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database() \
                     AND query LIKE 'DELETE FROM prompt_admissions%' AND \
                     cardinality(pg_blocking_pids(pid))>0)",
                )
                .fetch_one(pool)
                .await?
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await??;
        assert!(s.get("u", "a").await?.is_some());
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (deleted, released) = tokio::join!(deleting, release);
    released?;
    assert!(deleted?);
    s.insert(&a).await?;
    assert_eq!(s.prune_before(1002).await?, 1);
    s.insert(&a).await?;
    assert_eq!(s.purge_principal("u").await?, 1);
    s.insert(&a).await?;
    let epoch = s.history_epoch().await?;
    assert_eq!(s.clear().await?, 1);
    assert_eq!(
        s.insert_at_epoch(&a, epoch)
            .await
            .expect_err("old epoch")
            .downcast_ref::<PluginError>(),
        Some(&PluginError::Stale)
    );
    db.cleanup().await
}

const PROVIDER: &str = "INSERT INTO providers(id,name,vendor,protocol,base_url,api_key) VALUES('p','test','v','test','https://example.invalid','')";
fn winner<T>(a: Result<T, PluginError>, b: Result<T, PluginError>, expected: PluginError) -> T {
    match (a, b) {
        (Ok(value), Err(e)) | (Err(e), Ok(value)) => {
            assert_eq!(e, expected);
            value
        }
        _ => panic!("expected one winner"),
    }
}
#[tokio::test]
#[ignore = "PG 18"]
async fn package_cas_private_state_and_recovery() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[PROVIDER]).await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let storage: String = sqlx::query_scalar(
        "SELECT attstorage::text FROM pg_attribute WHERE \
         attrelid='vendor_private_state'::regclass AND attname='payload'",
    )
    .fetch_one(db.pool().primary())
    .await?;
    assert_eq!(storage, "x");
    let mut p = Package {
        vendor: "v",
        version: "1.0.0",
        source: PluginSource::Local,
        descriptor: &json!({}),
        digest: "d",
        data_epoch: 0,
        origin: None,
    };
    let (a, b) = tokio::join!(s.install_plugin(&p, None), s.install_plugin(&p, None));
    let r = winner(a, b, PluginError::Conflict);
    p.version = "2.0.0";
    p.data_epoch = 1;
    let (a, b) = tokio::join!(
        s.install_plugin(&p, Some(r.current)),
        s.install_plugin(&p, Some(r.current))
    );
    let next = winner(a, b, PluginError::Stale);
    assert_eq!(next.previous, Some(r.current));
    let state = PrivateState {
        format: "1".into(),
        payload: serde_json::to_vec(&json!({"n":1}))?,
    };
    assert_eq!(
        s.write_plugin_state("v", "p", 0, &state).await,
        Err(PluginError::Stale)
    );
    s.write_plugin_state("v", "p", 1, &state).await?;
    let read = s.read_plugin_state("v", "p", 1).await?.expect("state");
    assert!(read.payload == state.payload);
    let invalid = PrivateState {
        format: "1".into(),
        payload: vec![b' '; 262145],
    };
    assert_eq!(
        s.write_plugin_state("v", "p", 1, &invalid).await,
        Err(PluginError::Limit)
    );
    assert_eq!(
        s.set_plugin_enabled(" ", next.current, true).await,
        Err(PluginError::Invalid)
    );
    let disabled = s.set_plugin_enabled("v", next.current, false).await?;
    assert!(matches!(
        s.read_plugin_state("v", "p", 1).await,
        Err(PluginError::Stale)
    ));
    let enabled = s.set_plugin_enabled("v", disabled, true).await?;
    for _ in 0..2 {
        assert_eq!(
            s.set_plugin_recovery("p", "models", true).await?,
            ["models"]
        );
    }
    assert!(
        s.set_plugin_recovery("p", "models", false)
            .await?
            .is_empty()
    );
    let (a, b) = tokio::join!(
        s.install_plugin(&p, Some(enabled)),
        s.uninstall_plugin("v", enabled)
    );
    winner(a.map(|_| ()), b, PluginError::Stale);
    db.cleanup().await
}
fn source(id: &str, repo: u64) -> PluginSourceSummary {
    PluginSourceSummary {
        id: id.into(),
        repository_id: repo,
        repository: id.into(),
        url: "https://example.invalid".into(),
        official: false,
        public_key: "fixture".into(),
        fingerprint: "f".into(),
        trust_revision: 1,
        enabled: true,
        include_prerelease: false,
        auto_update: false,
        mirrored: None,
        checked_at: None,
        succeeded_at: None,
        error: None,
        refreshing: false,
    }
}
fn catalog(id: &str) -> CachedCatalog {
    CachedCatalog {
        source_id: id.into(),
        release_id: 1,
        release_tag: "v1".into(),
        release_url: "https://example.invalid".into(),
        prerelease: false,
        catalog: vec![],
        signature: "fixture".into(),
        catalog_asset_id: None,
        signature_asset_id: None,
        public_key_asset_id: None,
        public_key_size: None,
        catalog_updated_at: None,
        signature_updated_at: None,
        public_key_updated_at: None,
    }
}
#[tokio::test]
#[ignore = "PG 18"]
async fn catalogs_lock_order_and_check_takeover() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    s.put_plugin_source(&source("a", 1), None).await?;
    s.put_plugin_source(&source("b", 2), None).await?;
    let a = s.begin_catalog_refresh("a", 1).await?;
    let b = s.begin_catalog_refresh("b", 1).await?;
    let ca = [catalog("a")];
    let cb = [catalog("b")];
    let one = || CatalogRefresh {
        source: "a",
        generation: a,
        catalogs: &ca,
        incomplete: false,
    };
    let two = || CatalogRefresh {
        source: "b",
        generation: b,
        catalogs: &cb,
        incomplete: false,
    };
    let first = [one(), two()];
    let second = [two(), one()];
    let (x, y) = tokio::join!(s.replace_catalogs(&first), s.replace_catalogs(&second));
    winner(x, y, PluginError::Stale);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM vendor_plugin_catalogs")
            .fetch_one(pool)
            .await?,
        2
    );
    let origin = PluginInstallOrigin {
        source_id: "a".into(),
        repository_id: 1,
        repository: "a".into(),
        public_key_fingerprint: "f".into(),
        trust_revision: 1,
        release_id: 1,
        release_tag: "v1".into(),
        release_url: "https://example.invalid".into(),
        catalog_sha256: "c".into(),
        artifact_sha256: "d".into(),
    };
    let p = Package {
        vendor: "v",
        version: "1",
        source: PluginSource::Marketplace,
        descriptor: &json!({}),
        digest: "d",
        data_epoch: 0,
        origin: Some(&origin),
    };
    assert!(!s.record_plugin_digest("a", "v", "1", "d").await?);
    let rev = s.install_plugin(&p, None).await?;
    assert!(s.record_plugin_digest("a", "v", "1", "other").await?);
    assert_eq!(
        s.install_plugin(&p, Some(rev.current)).await,
        Err(PluginError::Conflict)
    );
    assert_eq!(
        s.claim_plugin_check(0).await.expect_err("invalid TTL"),
        PluginError::Invalid
    );
    assert_eq!(s.enqueue_plugin_checks("a").await?, 1);
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT FROM vendor_plugins WHERE vendor_id='v' FOR UPDATE")
        .fetch_one(&mut *lock)
        .await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), s.claim_plugin_check(60000))
            .await??
            .is_none()
    );
    lock.rollback().await?;
    let (x, y) = tokio::join!(s.claim_plugin_check(60000), s.claim_plugin_check(60000));
    let mut claims = [x?, y?].into_iter().flatten();
    let c = claims.next().expect("one claim");
    assert!(claims.next().is_none());
    sqlx::query(
        "UPDATE settings SET value=jsonb_set(value::jsonb,'{lease_until}','0')::text WHERE \
         name='vendor_plugin_check:v'",
    )
    .execute(pool)
    .await?;
    let next = s.claim_plugin_check(60000).await?.expect("takeover");
    assert!(next.generation > c.generation);
    assert_eq!(s.finish_plugin_check(&c).await, Err(PluginError::Stale));
    s.finish_plugin_check(&next).await?;
    assert_eq!(s.plugin_catalogs("a").await?.len(), 1);
    assert_eq!(s.enqueue_plugin_checks("a").await?, 1);
    let stale = s.claim_plugin_check(60000).await?.expect("new claim");
    let current = s.plugin_source("a").await?.expect("source");
    let mut disabled = current.clone();
    disabled.enabled = false;
    s.put_plugin_source(&disabled, Some(&current)).await?;
    assert_eq!(s.finish_plugin_check(&stale).await, Err(PluginError::Stale));
    s.delete_plugin_source(&disabled).await?;
    assert!(s.plugin_catalogs("a").await?.is_empty());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn journal_fork_retention_and_fences() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[PROVIDER]).await?;
    timezone(&db, "Asia/Shanghai").await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let p = Package {
        vendor: "v",
        version: "1",
        source: PluginSource::Local,
        descriptor: &json!({}),
        digest: "d",
        data_epoch: 0,
        origin: None,
    };
    s.install_plugin(&p, None).await?;
    let mut a = prompt("a");
    s.prompt_admissions().insert(&a).await?;
    a.atomic_lineage_created = true;
    assert_eq!(
        s.admit_plugin(&a, 0, Some("missing"), "l", 1)
            .await
            .expect_err("missing checkpoint")
            .downcast_ref::<PluginError>(),
        Some(&PluginError::Stale)
    );
    assert!(
        !s.prompt_admissions()
            .get("u", "a")
            .await?
            .expect("rollback")
            .atomic_lineage_created
    );
    assert!(s.admit_plugin(&a, 0, None, "l", 1).await?);
    assert!(
        s.prompt_admissions()
            .get("u", "a")
            .await?
            .expect("updated")
            .atomic_lineage_created
    );
    assert!(!s.admit_plugin(&a, 0, None, "l", 1).await?);
    assert_eq!(
        s.admit_plugin(&a, 0, None, "other", 1)
            .await
            .expect_err("limit")
            .downcast_ref::<PluginError>(),
        Some(&PluginError::Limit)
    );
    let l = Lease {
        principal: "u",
        admission: "a",
        id: "l",
    };
    let fence = s.advance_plugin_fence("v", "p", 0).await?;
    let j = Journal {
        lease: l,
        vendor: "v",
        provider: "p",
        epoch: 0,
        fence: fence.current,
        key: "k",
    };
    assert!(s.append_journal(j, "n1", None, "one").await?);
    assert!(!s.append_journal(j, "n1", None, "one").await?);
    assert!(s.append_journal(j, "n2", Some("n1"), "two").await?);
    let (x, y) = tokio::join!(
        s.cas_journal(j, 0, None, Some("n2")),
        s.cas_journal(j, 0, None, Some("n2"))
    );
    winner(x, y, PluginError::Stale);
    s.cas_model_turn(l, None, "cursor").await?;
    s.checkpoint_plugin(l, "cp").await?;
    assert_eq!(
        s.abandon_plugin_fork(l, "cp").await,
        Err(PluginError::Stale)
    );
    s.release_plugin_lease(l).await?;
    let mut b = a.clone();
    b.id = "b".into();
    b.parent_id = Some("a".into());
    assert!(s.admit_plugin(&b, 0, Some("cp"), "b1", 1).await?);
    let child = Journal {
        lease: Lease {
            admission: "b",
            id: "b1",
            ..l
        },
        ..j
    };
    assert_eq!(s.read_journal(child, "n1").await, Err(PluginError::Stale));
    assert_eq!(
        s.load_journal(child).await?.journal_head.as_deref(),
        Some("n2")
    );
    assert_eq!(s.read_journal(child, "n2").await?.1.as_deref(), Some("n1"));
    assert_eq!(s.read_journal(child, "n1").await?.0, "one");
    assert_eq!(
        s.advance_plugin_fence("v", "p", 0).await?.previous,
        Some(fence.current)
    );
    assert!(matches!(
        s.load_journal(child).await,
        Err(PluginError::Stale)
    ));
    timezone(&db, "UTC").await?;
    assert_eq!(s.collect_plugin_state(10, Duration::ZERO).await?.deleted, 0);
    s.prompt_admissions().clear().await?;
    assert_eq!(s.collect_plugin_state(10, Duration::ZERO).await?.deleted, 4);
    assert_eq!(s.collect_plugin_state(10, Duration::ZERO).await?.deleted, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM contents WHERE gc_candidate_at IS NOT NULL"
        )
        .fetch_one(db.pool().primary())
        .await?,
        2
    );
    db.cleanup().await
}
#[tokio::test]
#[ignore = "PG 18"]
async fn gc_does_not_swallow_unique_errors() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[
        "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at) \
         VALUES('u','a',clock_timestamp())",
        "CREATE FUNCTION reject_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE \
         unique_violation; END $$",
        "CREATE TRIGGER unique_failure BEFORE DELETE ON vendor_atomic_lineages FOR EACH ROW \
         EXECUTE FUNCTION reject_delete()",
    ])
    .await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    assert_eq!(
        s.collect_plugin_state(1, Duration::ZERO)
            .await
            .expect_err("not a foreign key"),
        PluginError::Conflict
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn gc_skips_claims_defers_fks_and_isolates_rows() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[
        "CREATE TABLE ext_pin(p text,a text,FOREIGN KEY(p,a) REFERENCES \
         vendor_atomic_lineages(principal,admission_id) DEFERRABLE INITIALLY DEFERRED)",
        "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at) SELECT \
         'u',n::text,clock_timestamp()-interval '1 day' FROM generate_series(1,8) n",
        "INSERT INTO ext_pin VALUES('u','1')",
    ])
    .await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT FROM vendor_atomic_lineages WHERE admission_id='2' FOR UPDATE")
        .fetch_one(&mut *lock)
        .await?;
    let (a, b) = tokio::join!(
        s.collect_plugin_state(4, Duration::ZERO),
        s.collect_plugin_state(4, Duration::ZERO)
    );
    let (a, b) = (a?, b?);
    assert_eq!(
        (
            a.claimed + b.claimed,
            a.deleted + b.deleted,
            a.deferred + b.deferred
        ),
        (7, 6, 1)
    );
    assert_eq!(s.collect_plugin_state(4, Duration::ZERO).await?.claimed, 0);
    lock.rollback().await?;
    assert_eq!(s.collect_plugin_state(4, Duration::ZERO).await?.deleted, 1);
    sqlx::query("DELETE FROM ext_pin").execute(pool).await?;
    sqlx::query(
        "UPDATE settings SET updated_at=clock_timestamp()-interval '61 seconds' WHERE \
         starts_with(name,'vendor_gc:')",
    )
    .execute(pool)
    .await?;
    assert_eq!(s.collect_plugin_state(4, Duration::ZERO).await?.deleted, 1);
    db.cleanup().await
}
