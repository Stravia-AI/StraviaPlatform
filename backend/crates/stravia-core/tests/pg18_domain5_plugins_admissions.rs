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
    assert_eq!(
        s.insert(&a)
            .await
            .expect_err("duplicate admission")
            .downcast_ref::<PluginError>(),
        Some(&PluginError::Conflict)
    );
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
    let mut middle = prompt("middle");
    middle.parent_id = Some(a.id.clone());
    s.insert(&middle).await?;
    let mut leaf = prompt("leaf");
    leaf.parent_id = Some(middle.id);
    s.insert(&leaf).await?;
    assert_eq!(s.purge_principal("u").await?, 3);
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
#[tokio::test]
#[ignore = "PG 18"]
async fn pruning_commits_batches_without_blocking_publishers() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let store = Pg18DomainStore::new(db.pool().clone());
    let s = store.prompt_admissions();
    s.insert_at_epoch(&prompt("parent"), 0).await?;
    for i in 0..257 {
        s.insert_at_epoch(&prompt(&format!("old-{i:03}")), 0)
            .await?;
    }
    // 第二批删除停在触发器，第一批应已提交，且持键共享锁的父节点仍可接入新子节点。
    sqlx::raw_sql(
        "CREATE FUNCTION gate_prune() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(52004); RETURN OLD; END $$;
         CREATE TRIGGER gate_prune BEFORE DELETE ON prompt_admissions
         FOR EACH ROW WHEN (OLD.id='old-256') EXECUTE FUNCTION gate_prune()",
    )
    .execute(pool)
    .await?;
    let mut gate = pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid() FROM pg_advisory_xact_lock(52004)")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT FROM prompt_admissions WHERE id='parent' FOR KEY SHARE")
        .fetch_one(&mut *gate)
        .await?;
    let other = Pg18DomainStore::new(db.pool().clone());
    let prune = tokio::spawn(async move { other.prompt_admissions().prune_before(1002).await });
    blocked_by(&db, pid).await?;
    assert!(s.get("u", "old-000").await?.is_none());
    let child = PromptAdmission {
        parent_id: Some("parent".into()),
        created_at_ms: 1002,
        ..prompt("live")
    };
    tokio::time::timeout(Duration::from_secs(5), s.insert_at_epoch(&child, 0)).await??;
    gate.commit().await?;
    assert_eq!(prune.await??, 257);
    assert!(s.get("u", "parent").await?.is_some());
    assert_eq!(s.get("u", "live").await?, Some(child));
    db.cleanup().await
}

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
    let mut reader = pool.begin().await?;
    sqlx::query("SELECT FROM vendor_plugins WHERE vendor_id='v' FOR SHARE")
        .fetch_one(&mut *reader)
        .await?;
    let (x, y) = tokio::join!(s.claim_plugin_check(60000), s.claim_plugin_check(60000));
    reader.commit().await?;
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
    assert_eq!(s.enqueue_plugin_checks("a").await?, 1);
    sqlx::query(
        "INSERT INTO settings(name,value) \
         VALUES('vendor_plugin_auto_update_status:v','old'),('vendor_plugin_auto_update_status:\
         batch:v','old')",
    )
    .execute(pool)
    .await?;
    let local = Package {
        source: PluginSource::Local,
        origin: None,
        ..p
    };
    let next = s.install_plugin(&local, Some(rev.current)).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM settings WHERE name IN \
             ('vendor_plugin_check:v','vendor_plugin_auto_update_status:v','\
             vendor_plugin_auto_update_status:batch:v')"
        )
        .fetch_one(pool)
        .await?,
        0
    );
    assert!(!s.record_plugin_digest("a", "v", "2", "d").await?);
    s.install_plugin(&Package { version: "2", ..p }, Some(next.current))
        .await?;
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
        Some(&PluginError::MissingLineage)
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
    let mut reader = db.pool().primary().begin().await?;
    sqlx::query("SELECT FROM content_scopes WHERE principal='u' FOR KEY SHARE")
        .fetch_one(&mut *reader)
        .await?;
    assert!(
        tokio::time::timeout(
            Duration::from_secs(3),
            s.append_journal(j, "n2", Some("n1"), "two")
        )
        .await??
    );
    reader.commit().await?;
    assert!(matches!(
        s.load_journal(Journal {
            key: &"界".repeat(43),
            ..j
        })
        .await,
        Err(PluginError::Limit)
    ));
    assert_eq!(
        s.cas_model_turn(l, None, "bad\0cursor").await,
        Err(PluginError::Invalid)
    );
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
    // 复制 cells 的 provider 外键可能阻塞，不能从等待前开始消耗 120 秒租期。
    let mut gate = db.pool().primary().begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM providers WHERE id='p' FOR UPDATE")
            .fetch_one(&mut *gate)
            .await?;
    let unlock = async {
        blocked_by(&db, pid).await?;
        // 等待复制时尚未占有未饱和的父行，包括键共享锁。
        sqlx::query(
            "SELECT FROM vendor_atomic_checkpoints WHERE checkpoint_id='cp' FOR UPDATE NOWAIT",
        )
        .fetch_one(&mut *gate)
        .await?;
        let earliest: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT clock_timestamp()+interval '120 seconds'")
                .fetch_one(&mut *gate)
                .await?;
        gate.commit().await?;
        Ok::<_, anyhow::Error>(earliest)
    };
    let (inserted, earliest) =
        tokio::try_join!(s.admit_plugin(&b, 0, Some("cp"), "b1", 1), unlock)?;
    assert!(inserted);
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT expires_at >= $1 FROM vendor_atomic_leases WHERE principal='u' AND admission_id='b' AND lease_id='b1'"
    ).bind(earliest).fetch_one(db.pool().primary()).await?);
    // 已有子分支申请另一份租约时不能重复制 cells；上限失败必须保留原租约和计数。
    let limited = s
        .admit_plugin(&b, 0, Some("cp"), "b2", 1)
        .await
        .unwrap_err();
    assert_eq!(
        limited.downcast_ref::<PluginError>(),
        Some(&PluginError::Limit)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT fork_count FROM vendor_atomic_checkpoints WHERE checkpoint_id='cp'"
        )
        .fetch_one(db.pool().primary())
        .await?,
        1
    );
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
            "SELECT count(*) FROM contents WHERE gc_candidate_at IS NULL AND gc_mark_xid IS NULL AND scope_id IN (SELECT scope_id FROM content_gc_dirty_scopes)"
        )
        .fetch_one(db.pool().primary())
        .await?,
        2
    );
    db.cleanup().await
}
#[tokio::test]
#[ignore = "PG 18"]
async fn fallback_owns_live_journal_pins() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[PROVIDER]).await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    s.install_plugin(
        &Package {
            vendor: "custom",
            version: "1",
            source: PluginSource::Local,
            descriptor: &json!({"kind":"fallback"}),
            digest: "d",
            data_epoch: 7,
            origin: None,
        },
        None,
    )
    .await?;
    let mut a = prompt("a");
    a.atomic_lineage_created = true;
    s.admit_plugin(&a, 0, None, "l", 1).await?;
    let j = Journal {
        lease: Lease {
            principal: "u",
            admission: "a",
            id: "l",
        },
        vendor: "v",
        provider: "p",
        epoch: 7,
        fence: s.advance_plugin_fence("v", "p", 7).await?.current,
        key: &"x".repeat(128),
    };
    assert!(s.append_journal(j, "node", None, "one").await?);
    assert_eq!(s.collect_plugin_state(10, Duration::ZERO).await?.deleted, 0);
    assert_eq!(s.read_journal(j, "node").await?.0, "one");
    db.cleanup().await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn expired_unpublished_fork_returns_slot_before_concurrent_forks() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let s = Pg18DomainStore::new(db.pool().clone());
    let mut root = prompt("parent");
    root.atomic_lineage_created = true;
    s.admit_plugin(&root, 0, None, "l", 1).await?;
    let lease = Lease {
        principal: "u",
        admission: "parent",
        id: "l",
    };
    s.checkpoint_plugin(lease, "cp").await?;
    let child = |id: &str| PromptAdmission {
        id: id.into(),
        parent_id: Some(root.id.clone()),
        ..root.clone()
    };
    let abandoned = Lease {
        admission: "abandoned",
        ..lease
    };
    s.admit_plugin(&child(abandoned.admission), 0, Some("cp"), "l", 1)
        .await?;
    sqlx::query(
        "UPDATE vendor_atomic_leases SET expires_at=clock_timestamp() WHERE \
         admission_id='abandoned'",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        s.renew_plugin_lease(abandoned, 120_000).await,
        Err(PluginError::Stale)
    );
    assert_eq!(
        s.release_plugin_lease(abandoned).await,
        Err(PluginError::Stale)
    );
    let linear_state = async |id: &str| {
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT c.fork_count, l.branched FROM vendor_atomic_checkpoints c \
             JOIN vendor_atomic_lineages l USING(principal) WHERE c.checkpoint_id='cp' AND l.admission_id=$1",
        ).bind(id).fetch_one(pool).await
    };
    assert_eq!(linear_state(abandoned.admission).await?, (1, false));
    s.abandon_plugin_fork(abandoned, "cp").await?;
    assert_eq!(linear_state(abandoned.admission).await?, (0, false));
    s.admit_plugin(&child("retry"), 0, Some("cp"), "l", 1)
        .await?;
    assert_eq!(linear_state("retry").await?, (1, false));
    s.abandon_plugin_fork(
        Lease {
            admission: "retry",
            ..lease
        },
        "cp",
    )
    .await?;
    assert_eq!(
        s.abandon_plugin_fork(abandoned, "cp").await,
        Err(PluginError::Stale)
    );
    let (x, y) = (child("x"), child("y"));
    let (left, right) = tokio::join!(
        s.admit_plugin(&x, 0, Some("cp"), "l", 1),
        s.admit_plugin(&y, 0, Some("cp"), "l", 1)
    );
    assert!(left? && right?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT fork_count FROM vendor_atomic_checkpoints WHERE checkpoint_id='cp'"
        )
        .fetch_one(pool)
        .await?,
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, bool>(
            "SELECT branched FROM vendor_atomic_lineages WHERE admission_id IN ('x','y') ORDER BY \
             branched"
        )
        .fetch_all(pool)
        .await?,
        [false, true]
    );
    for admission in ["x", "y"] {
        s.abandon_plugin_fork(Lease { admission, ..lease }, "cp")
            .await?;
    }
    // 饱和路径只持键共享锁，可与非键更新并行。
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT FROM vendor_atomic_checkpoints WHERE checkpoint_id='cp' FOR NO KEY UPDATE")
        .fetch_one(&mut *gate)
        .await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        s.admit_plugin(&child("z"), 0, Some("cp"), "l", 1),
    )
    .await??;
    gate.commit().await?;
    assert_eq!(linear_state("z").await?, (2, true));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn plugin_admission_maps_storage_failures_and_rolls_back() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[
        "CREATE FUNCTION reject_lease() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE \
         foreign_key_violation; END $$",
        "CREATE TRIGGER reject_lease BEFORE INSERT ON vendor_atomic_leases FOR EACH ROW EXECUTE \
         FUNCTION reject_lease()",
    ])
    .await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let mut a = prompt("a");
    a.atomic_lineage_created = true;
    let error = s
        .admit_plugin(&a, 0, None, "l", 1)
        .await
        .expect_err("FK violation");
    assert_eq!(
        error.downcast_ref::<PluginError>(),
        Some(&PluginError::Reference)
    );
    assert!(s.prompt_admissions().get("u", "a").await?.is_none());
    db.cleanup().await
}

// 只在数据库确实观察到等待链后放行，不靠定时猜测并发顺序。
async fn blocked_by(db: &Pg18V2TestDb, pid: i32) -> anyhow::Result<i32> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(waiter) = sqlx::query_scalar::<_, i32>(
                "SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND \
                 $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(pid)
            .fetch_optional(db.pool().primary())
            .await?
            {
                return Ok::<_, sqlx::Error>(waiter);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??)
}

// 让真正的 providers.delete 在级联前先持有 b，再以相反顺序与 GC 争抢 a、b。
async fn cascade_race(seed: &[&str]) -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(seed).await?;
    let s = Pg18DomainStore::new(db.pool().clone());
    let pool = db.pool().primary();
    sqlx::query(
        "CREATE TRIGGER hold_second BEFORE DELETE ON providers FOR EACH ROW EXECUTE FUNCTION \
         hold_second()",
    )
    .execute(pool)
    .await?;
    let mut gate = pool.begin().await?;
    let pid =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM settings WHERE name='gate' FOR UPDATE")
            .fetch_one(&mut *gate)
            .await?;
    let ready = Barrier::new(2);
    let delete = async {
        ready.wait().await;
        s.providers().delete("p").await
    };
    let collect = async {
        ready.wait().await;
        let provider = blocked_by(&db, pid).await?;
        let gc = s.collect_plugin_state(2, Duration::ZERO);
        tokio::pin!(gc);
        let result = tokio::select! {
            result=&mut gc=>{gate.commit().await?;result},
            wait=blocked_by(&db,provider)=>{wait?;gate.commit().await?;gc.await}
        };
        Ok::<_, anyhow::Error>(result?)
    };
    let (deletion, gc) = tokio::join!(delete, collect);
    deletion?;
    let stats = gc?;
    assert_eq!((stats.deleted, stats.deferred), (1, 1));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()"
        )
        .fetch_one(pool)
        .await?,
        0
    );
    db.cleanup().await
}
#[tokio::test]
#[ignore = "PG 18"]
async fn gc_lineage_vs_provider_cascade() -> anyhow::Result<()> {
    cascade_race(&[
        PROVIDER,
        "INSERT INTO settings(name,value) VALUES('gate','')",
        "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at) SELECT \
         'u',id,clock_timestamp() FROM (VALUES ('b'),('a')) v(id)",
        "INSERT INTO \
         vendor_atomic_cells(vendor_id,provider_id,principal,admission_id,cell_key,revision) \
         SELECT 'v','p','u',admission_id,'k',1 FROM vendor_atomic_lineages ORDER BY admission_id \
         DESC",
        "CREATE FUNCTION hold_second() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM FROM \
         vendor_atomic_cells WHERE admission_id='b' FOR UPDATE; PERFORM FROM settings WHERE \
         name='gate' FOR UPDATE; RETURN OLD; END $$",
    ])
    .await
}
#[tokio::test]
#[ignore = "PG 18"]
async fn gc_checkpoint_vs_provider_cascade() -> anyhow::Result<()> {
    cascade_race(&[
        PROVIDER,
        "INSERT INTO settings(name,value) VALUES('gate','')",
        "INSERT INTO \
         vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at) \
         SELECT 'u',id,id,'l',clock_timestamp() FROM (VALUES ('b'),('a')) v(id)",
        "INSERT INTO \
         vendor_atomic_checkpoint_cells(vendor_id,provider_id,principal,checkpoint_id,cell_key,\
         revision) SELECT 'v','p','u',checkpoint_id,'k',1 FROM vendor_atomic_checkpoints ORDER BY \
         checkpoint_id DESC",
        "CREATE FUNCTION hold_second() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM FROM \
         vendor_atomic_checkpoint_cells WHERE checkpoint_id='b' FOR UPDATE; PERFORM FROM settings \
         WHERE name='gate' FOR UPDATE; RETURN OLD; END $$",
    ])
    .await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn gc_respects_renewal_and_checkpoint_locks() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[
        "INSERT INTO settings(name,value) VALUES('gate','')",
        "CREATE FUNCTION hold_renew() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM FROM \
         settings WHERE name='gate' FOR UPDATE; RETURN NEW; END $$",
        "CREATE TRIGGER hold_renew BEFORE UPDATE ON vendor_atomic_leases FOR EACH ROW EXECUTE \
         FUNCTION hold_renew()",
        "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at) SELECT \
         'u',id,clock_timestamp() FROM (VALUES ('a'),('b')) v(id)",
        "INSERT INTO \
         vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at) \
         SELECT 'u',admission_id,admission_id,'l',created_at FROM vendor_atomic_lineages",
    ])
    .await?;
    let pool = db.pool().primary();
    let s = Pg18DomainStore::new(db.pool().clone());
    let mut gate = pool.begin().await?;
    let pid =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM settings WHERE name='gate' FOR UPDATE")
            .fetch_one(&mut *gate)
            .await?;
    sqlx::query(
        "INSERT INTO vendor_atomic_leases SELECT \
         principal,admission_id,'l',statement_timestamp()+interval '2 seconds' FROM \
         vendor_atomic_lineages",
    )
    .execute(pool)
    .await?;
    // b 同 turn_nodes::lock_checkpoint；a 真正调用 renew_plugin_lease，提交前跨过旧截止时间。
    sqlx::query(
        "SELECT FROM vendor_atomic_leases l JOIN vendor_atomic_checkpoints c \
         USING(principal,admission_id,lease_id) WHERE l.admission_id='b' AND \
         expires_at>clock_timestamp() FOR UPDATE OF l FOR KEY SHARE OF c",
    )
    .fetch_one(&mut *gate)
    .await?;
    let renew = s.renew_plugin_lease(
        Lease {
            principal: "u",
            admission: "a",
            id: "l",
        },
        120_000,
    );
    let collect = async {
        blocked_by(&db, pid).await?;
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM vendor_atomic_leases WHERE expires_at>clock_timestamp())",
        )
        .fetch_one(pool)
        .await?
        {
            tokio::task::yield_now().await;
        }
        let stats = s.collect_plugin_state(10, Duration::ZERO).await?;
        gate.commit().await?;
        Ok::<_, anyhow::Error>(stats)
    };
    let (renew, gc) = tokio::join!(renew, collect);
    renew?;
    assert_eq!(gc?.deleted, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM vendor_atomic_lineages JOIN vendor_atomic_checkpoints \
             USING(principal,admission_id)"
        )
        .fetch_one(pool)
        .await?,
        2
    );
    assert_eq!(s.collect_plugin_state(10, Duration::ZERO).await?.deleted, 2);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT expires_at>clock_timestamp() FROM vendor_atomic_leases l JOIN \
             vendor_atomic_checkpoints USING(principal,admission_id,lease_id) WHERE \
             l.admission_id='a'"
        )
        .fetch_one(pool)
        .await?
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "PG 18"]
async fn enqueue_rechecks_disabled_after_wait() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let s = Pg18DomainStore::new(db.pool().clone());
    s.put_plugin_source(&source("a", 1), None).await?;
    sqlx::query(
        "INSERT INTO \
         vendor_plugins(vendor_id,version,source,descriptor,digest,revision,data_epoch,\
         installed_at,origin) VALUES('v','1','marketplace','{}','d',1,0,clock_timestamp(),$1)",
    )
    .bind(json!({"source_id":"a"}).to_string())
    .execute(pool)
    .await?;
    let mut tx = pool.begin().await?;
    let pid = sqlx::query_scalar(
        "UPDATE vendor_plugins SET revision=revision+1 WHERE vendor_id='v' RETURNING \
         pg_backend_pid()",
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO settings(name,value) VALUES('vendor_plugin_disabled:v','1')")
        .execute(&mut *tx)
        .await?;
    let disable = async {
        blocked_by(&db, pid).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (disabled, n) = tokio::join!(disable, s.enqueue_plugin_checks("a"));
    disabled?;
    assert_eq!(n?, 0);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM settings WHERE name='vendor_plugin_check:v')"
        )
        .fetch_one(pool)
        .await?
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
