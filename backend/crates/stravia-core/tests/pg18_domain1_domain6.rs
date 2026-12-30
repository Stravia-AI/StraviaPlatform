use anyhow::Context;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use stravia_core::instance_window::{WindowError, store_pg18::Pg18Window};
use stravia_core::{
    db::models::{CreateApiKey, UpdateApiKey, UpdateProject, UpsertOAuthCredential},
    storage::{
        pg18::Pg18DomainStore,
        traits::{NewAdminIdentity, NewAdminSession, StorageBootstrap},
    },
};
use stravia_core_test_support::Pg18V2TestDb;
use stravia_runtime_contract::{
    db::{DbError, DbValue, ExtensionTx},
    domain_view::{CeAdminAuthView, CeApiKeyView},
    usage::{BeforeKeyDeletedHook, FreeWindowMode, HookError, WindowHookError, WindowPolicyHook},
};

#[derive(Default)]
struct CleanupHook {
    fail: AtomicBool,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl BeforeKeyDeletedHook for CleanupHook {
    async fn before_key_deleted(
        &self,
        tx: &mut dyn ExtensionTx,
        id: &str,
    ) -> Result<(), HookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let rows = tx
            .execute(
                "INSERT INTO test_gc SELECT key_id FROM test_sessions WHERE key_id=$1",
                &[DbValue::text(id)],
            )
            .await?;
        if rows != 1 {
            return Err(HookError::Other("missing session before cascade".into()));
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(HookError::Unavailable("gc offline".into()));
        }
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn before_delete_is_atomic_with_ledger_and_foreign_keys() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[
        "CREATE TABLE test_sessions(key_id text REFERENCES api_keys(id) ON DELETE CASCADE)",
        "CREATE TABLE test_gc(key_id text PRIMARY KEY)",
        "CREATE TABLE test_blocker(key_id text REFERENCES api_keys(id) ON DELETE RESTRICT)",
    ])
    .await?;
    let pool = db.pool().primary();
    let hook = Arc::new(CleanupHook::default());
    let store = Pg18DomainStore::new(db.pool().clone()).with_before_key_deleted(hook.clone());
    let keys = store.api_keys();
    let key=keys.create(None,serde_json::from_value(json!({"name":"bound","spend_limit":"1","spend_reset_policy":{"type":"monthly","day":1,"time":"00:00","timezone":"UTC"}}))?).await?;
    sqlx::query("INSERT INTO test_sessions VALUES ($1)")
        .bind(&key.id)
        .execute(pool)
        .await?;
    let state = || async {
        sqlx::query_as::<_,(bool,bool,bool,bool)>("SELECT EXISTS(SELECT FROM api_keys WHERE id=$1),
            EXISTS(SELECT FROM spend_ledgers WHERE owner_kind=1 AND owner_id=$1 AND reset_policy IS NOT NULL),
            EXISTS(SELECT FROM test_sessions WHERE key_id=$1),EXISTS(SELECT FROM test_gc WHERE key_id=$1)")
            .bind(&key.id).fetch_one(pool).await
    };
    hook.fail.store(true, Ordering::SeqCst);
    let err = keys.delete(&key.id).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref::<HookError>(),Some(HookError::Unavailable(reason)) if reason=="gc offline")
    );
    assert_eq!(state().await?, (true, true, true, false));
    hook.fail.store(false, Ordering::SeqCst);
    sqlx::query("INSERT INTO test_blocker VALUES ($1)")
        .bind(&key.id)
        .execute(pool)
        .await?;
    let err = keys.delete(&key.id).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="test_blocker_key_id_fkey")
    );
    assert_eq!(state().await?, (true, true, true, false));
    sqlx::query("DELETE FROM test_blocker WHERE key_id=$1")
        .bind(&key.id)
        .execute(pool)
        .await?;
    keys.delete(&key.id).await?;
    keys.delete(&key.id).await?;
    assert_eq!(state().await?, (false, false, false, true));
    assert_eq!(hook.calls.load(Ordering::SeqCst), 3);
    db.cleanup().await
}

struct Policy {
    current: Result<FreeWindowMode, WindowHookError>,
    pinned: Result<FreeWindowMode, WindowHookError>,
}
#[async_trait::async_trait]
impl WindowPolicyHook for Policy {
    async fn current_policy(&self, _: &str) -> Result<FreeWindowMode, WindowHookError> {
        self.current.clone()
    }
    async fn pin_policy_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        instance: &str,
    ) -> Result<FreeWindowMode, WindowHookError> {
        if tx
            .fetch_optional(
                "SELECT instance_id FROM instance_window_shard_state WHERE instance_id=$1 AND shard_id=0",
                &[DbValue::text(instance)],
            )
            .await?
            .is_none()
        {
            return Err(WindowHookError::Unavailable("missing anchor".into()));
        }
        self.pinned.clone()
    }
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn window_rechecks_policy_and_advances_clock_once() -> anyhow::Result<()> {
    // 仅测试库安装探针。同一事务第二次更新热行会违反主键。
    let db=Pg18V2TestDb::open_from_env_or_local(&[
        "CREATE TABLE test_updates(id bigint PRIMARY KEY)",
        "CREATE FUNCTION count_updates() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO test_updates VALUES (txid_current()); RETURN NEW; END $$",
        "CREATE TRIGGER watch_updates AFTER UPDATE ON instance_window_shard_state FOR EACH ROW EXECUTE FUNCTION count_updates()",
    ]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    use FreeWindowMode::{CountOnly, Enforce};
    let window = |mode, current, pinned| {
        store
            .instance_window("policy", mode)
            .with_policy(Arc::new(Policy { current, pinned }))
    };
    let count = window(CountOnly, Ok(Enforce), Err(WindowHookError::Clock));
    count.admit().await?;
    assert_eq!(count.status().await?.limit, None);
    let limited = window(Enforce, Ok(Enforce), Ok(Enforce));
    assert_eq!(limited.status().await?.available, Some(9999));
    sqlx::query("UPDATE instance_window_counts SET cumulative=10000 WHERE instance_id=$1")
        .bind("policy")
        .execute(db.pool().primary())
        .await?;
    let switched = window(Enforce, Ok(CountOnly), Ok(Enforce));
    switched.check().await?;
    assert!(matches!(
        switched.admit().await,
        Err(WindowError::Exhausted { .. })
    ));
    window(Enforce, Ok(Enforce), Ok(CountOnly)).admit().await?;
    let broken = window(
        Enforce,
        Err(WindowHookError::Clock),
        Err(WindowHookError::Unavailable("offline".into())),
    );
    assert_eq!(broken.check().await, Err(WindowError::Clock));
    assert_eq!(broken.admit().await, Err(WindowError::Unavailable));
    assert_eq!(limited.status().await?.total, 10001);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn delete_sees_ledger_committed_during_parent_lock_wait() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool().primary();
    let store = Pg18DomainStore::new(db.pool().clone());
    let project = store
        .projects()
        .create(serde_json::from_value(json!({"name":"race"}))?)
        .await?;
    let key = store
        .api_keys()
        .create(
            None,
            CreateApiKey {
                name: "race".into(),
                project_id: Some(project.id.clone()),
                ..Default::default()
            },
        )
        .await?;
    for (kind, id) in [(1_i16, key.id), (2, project.id)] {
        // 模拟首次配置周期：父行已锁住，新账本尚未提交。
        let mut writer = pool.begin().await?;
        let lock = if kind == 1 {
            "SELECT id FROM api_keys WHERE id=$1 FOR NO KEY UPDATE"
        } else {
            "SELECT id FROM projects WHERE id=$1 FOR NO KEY UPDATE"
        };
        sqlx::query(lock).bind(&id).fetch_one(&mut *writer).await?;
        sqlx::query("INSERT INTO spend_ledgers(owner_kind,owner_id) VALUES ($1,$2)")
            .bind(kind)
            .bind(&id)
            .execute(&mut *writer)
            .await?;
        let release = async {
            tokio::time::timeout(std::time::Duration::from_secs(5),async {
                loop {
                    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))").fetch_one(&mut *writer).await?;
                    if blocked {return Ok::<_,sqlx::Error>(());}
                    tokio::task::yield_now().await;
                }
            }).await??;
            writer.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        let delete = async {
            if kind == 1 {
                store.api_keys().delete(&id).await
            } else {
                store.projects().delete(&id).await
            }
        };
        tokio::try_join!(release, delete)?;
        let remaining: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM spend_ledgers WHERE owner_kind=$1 AND owner_id=$2)",
        )
        .bind(kind)
        .bind(&id)
        .fetch_one(pool)
        .await?;
        assert!(!remaining, "orphan ledger for owner kind {kind}");
    }
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn oauth_normalizes_legacy_metadata_and_scopes() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key,auth_mode) VALUES ($1,$1,'test','https://example.invalid','','oauth')").bind("p").execute(db.pool().primary()).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let oauth = store.oauth_credentials();
    assert!(oauth.list_for_providers(&[]).await?.is_empty());
    for (meta, expected) in [
        (Some("null"), json!({})),
        (None, json!({})),
        (Some(" "), json!({})),
        (Some("{}"), json!({})),
        (Some("[1]"), json!({"raw":[1]})),
    ] {
        let saved = oauth
            .upsert(
                "p",
                UpsertOAuthCredential {
                    meta: meta.map(str::to_owned),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved.meta)?,
            expected
        );
        assert_eq!(saved.scopes, "[]");
        let lease = oauth
            .try_begin_refresh("p", saved.status_version)
            .await?
            .context("lease")?;
        let updated = oauth
            .complete_refresh(
                "p",
                lease.status_version,
                UpsertOAuthCredential {
                    meta: meta.map(str::to_owned),
                    scopes: Some("read write".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&updated.meta)?,
            expected
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&updated.scopes)?,
            json!(["read", "write"])
        );
    }
    db.cleanup().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PG 18"]
async fn window_crosses_strict_threshold_without_overshoot() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool();
    for (mode, attempts, expected) in [
        (FreeWindowMode::CountOnly, 9408, 9408),
        (FreeWindowMode::Enforce, 640, 592),
    ] {
        let window = Pg18Window::new(pool.clone(), "threshold", mode);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..64 {
            let w = window.clone();
            tasks.spawn(async move {
                let mut accepted = 0;
                for _ in 0..attempts / 64 {
                    match w.admit().await {
                        Ok(()) => accepted += 1,
                        Err(WindowError::Exhausted { .. }) => (),
                        Err(error) => return Err(error),
                    }
                }
                Ok(accepted)
            });
        }
        let mut accepted = 0;
        while let Some(result) = tasks.join_next().await {
            accepted += result??;
        }
        assert_eq!(accepted, expected);
    }
    let window = Pg18Window::new(pool.clone(), "threshold", FreeWindowMode::Enforce);
    assert_eq!(window.status().await?.total, 10_000);
    let buckets: i64 = sqlx::query_scalar(
        "SELECT sum(request_count)::bigint FROM instance_window_minute_buckets WHERE instance_id='threshold'",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(buckets, 10_000);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn window_weighted_release_and_cleanup_drain() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO instance_window_counts(instance_id,shard_id,started_at,cumulative)
        SELECT 'weighted', i, now()-n*interval '1 day', 4-n
        FROM generate_series(0,31) i CROSS JOIN generate_series(2,3) n",
    )
    .execute(pool.primary())
    .await?;
    let middle: i64 = sqlx::query_scalar(
        "WITH stamp AS (SELECT date_trunc('milliseconds',now())-interval '1 hour' AS t),
        ins AS (INSERT INTO instance_window_counts(instance_id,shard_id,started_at,cumulative)
            SELECT 'weighted', i, t+ms*interval '1 millisecond', n FROM stamp CROSS JOIN
            (VALUES (0,-1,4),(0,0,6),(1,0,5),(1,1,10004)) v(i,ms,n))
        SELECT (extract(epoch FROM t)*1000)::bigint FROM stamp",
    )
    .fetch_one(pool.primary())
    .await?;
    let enforce = Pg18Window::new(pool.clone(), "weighted", FreeWindowMode::Enforce);
    let status = enforce.status().await?;
    // 2 + (2+3) + 9999。退出首组仍满额，第二毫秒两个分片整组退出后才有名额。
    assert_eq!(status.total, 10_006);
    assert_eq!(status.earliest_release_at_ms, Some(middle + 86_400_000));
    let count = Pg18Window::new(pool.clone(), "weighted", FreeWindowMode::CountOnly);
    for _ in 0..32 {
        count.admit().await?;
    }
    count.drain_cleanup().await;
    let bases: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(cumulative)::bigint FROM instance_window_counts
        WHERE instance_id='weighted' AND started_at<now()-interval '1 day'",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(bases, (32, 64));
    assert_eq!(enforce.status().await?.total, 10_038);
    db.cleanup().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PG 18"]
async fn window_shards_rollover_and_concurrent_last_slot() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = db.pool();
    let count = Pg18Window::new(pool.clone(), "instance", FreeWindowMode::CountOnly);
    let enforce = Pg18Window::new(pool.clone(), "instance", FreeWindowMode::Enforce);
    assert!(!count.admit_if(|| false).await?);
    assert_eq!(enforce.status().await?.available, Some(10_000));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let window = count.clone();
        tasks.spawn(async move {
            for _ in 0..625 {
                window.admit().await?;
            }
            Ok::<_, WindowError>(())
        });
    }
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    let snapshot = count.status().await?;
    assert_eq!(
        (snapshot.total, snapshot.limit, snapshot.available),
        (10_000, None, None)
    );
    assert_eq!(enforce.status().await?.available, Some(0));
    let totals: Vec<i64> = sqlx::query_scalar(
        "SELECT sum(request_count)::bigint FROM instance_window_minute_buckets
         WHERE instance_id=$1 GROUP BY shard",
    )
    .bind("instance")
    .fetch_all(pool.primary())
    .await?;
    assert_eq!(totals.len(), 32);
    assert_eq!(totals.iter().sum::<i64>(), 10_000);
    assert!(totals.iter().all(|n| (312..=313).contains(n)));
    // 导入既有前缀：满 24h 的整组退出，一小时后的组仍在窗口内。
    sqlx::query(
        "INSERT INTO instance_window_counts(instance_id,started_at,cumulative) VALUES
        ($1,date_trunc('milliseconds',now())-interval '24 hours',100),
        ($1,date_trunc('milliseconds',now())-interval '23 hours',10099)",
    )
    .bind("edge")
    .execute(pool.primary())
    .await?;
    let edge = Pg18Window::new(pool.clone(), "edge", FreeWindowMode::Enforce);
    assert_eq!(edge.status().await?.available, Some(1));
    edge.check().await?;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let window = edge.clone();
        tasks.spawn(async move { window.admit().await });
    }
    let mut accepted = 0;
    while let Some(result) = tasks.join_next().await {
        match result? {
            Ok(()) => accepted += 1,
            Err(WindowError::Exhausted { retry_after, .. }) => {
                assert!((1..=3600).contains(&retry_after))
            }
            Err(e) => return Err(e.into()),
        }
    }
    assert_eq!(accepted, 1);
    assert_eq!(edge.status().await?.total, 10_000);
    let unlimited = Pg18Window::new(pool.clone(), "edge", FreeWindowMode::CountOnly);
    unlimited.admit().await?;
    let full = edge.status().await?;
    assert_eq!((full.total, full.available), (10_001, Some(0)));
    assert!(
        matches!(edge.check().await,Err(WindowError::Exhausted{at_ms,..}) if Some(at_ms)==full.earliest_release_at_ms)
    );
    sqlx::query("UPDATE instance_window_shard_state SET last_clock_at=now()+interval '1 hour' WHERE instance_id=$1 AND shard_id=0").bind("edge").execute(pool.primary()).await?;
    assert_eq!(edge.admit().await, Err(WindowError::Clock));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn identity_revision_refresh_and_revocation() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let admin = store.admin_identity();
    let random = || uuid::Uuid::new_v4().to_string();
    let (password, secret, refresh, next) = (random(), random(), random(), random());
    let identity = || NewAdminIdentity {
        username: Some("admin"),
        password_hash: Some(&password),
        jwt_secret: &secret,
    };
    assert!(admin.create_identity(identity()).await?);
    assert!(!admin.create_identity(identity()).await?);
    assert_eq!(
        admin
            .load_identity()
            .await?
            .context("identity")?
            .credential_revision,
        1
    );
    let session = |credential_revision| NewAdminSession {
        id: "one",
        credential_revision,
        refresh_hash: &refresh,
        expires_at: 2_000_000_000,
    };
    assert!(!admin.create_session(session(2)).await?);
    assert!(admin.create_session(session(1)).await?);
    assert_eq!(
        admin
            .load_session_by_refresh_hash(&refresh)
            .await?
            .context("session")?
            .expires_at,
        2_000_000_000
    );
    assert!(admin.rotate_refresh("one", &refresh, &next).await?);
    assert!(
        admin
            .load_session_by_refresh_hash(&refresh)
            .await?
            .is_none()
    );
    let views = db.pool().pg_domain_views();
    assert_eq!(
        views
            .verify_admin_session("one", 1_900_000_000_000)
            .await?
            .context("active")?
            .credential_revision,
        1
    );
    assert!(
        views
            .verify_admin_session("one", 2_000_000_000_000)
            .await?
            .is_none()
    );
    admin.revoke_session("one").await?;
    assert!(
        views
            .verify_admin_session("one", 1_900_000_000_000)
            .await?
            .is_none()
    );
    assert!(
        admin
            .load_session_by_id("one")
            .await?
            .context("session")?
            .revoked
    );
    assert!(!admin.rotate_refresh("one", &next, &refresh).await?);
    assert!(
        admin
            .update_credentials_and_revoke_all(1, None, &random())
            .await?
            .is_some()
    );
    assert!(!admin.update_username(1, "stale").await?);
    let replacement = random();
    let (created, recovered) = tokio::try_join!(
        admin.create_session(NewAdminSession {
            id: "two",
            ..session(2)
        }),
        admin.recover_credentials_and_revoke_all("restored", &replacement)
    )?;
    assert!(recovered);
    if created {
        assert!(
            admin
                .load_session_by_id("two")
                .await?
                .context("racing session")?
                .revoked
        );
    }
    assert!(
        views
            .verify_admin_session("two", 1_900_000_000_000)
            .await?
            .is_none()
    );
    assert_eq!(
        admin
            .load_identity()
            .await?
            .context("restored")?
            .credential_revision,
        3
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn project_key_scope_and_spend() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let projects = store.projects();
    let keys = store.api_keys();
    let access = store.auth_access();
    let views = db.pool().pg_domain_views();
    assert_eq!(
        projects.get_default().await?.context("default")?.id,
        "default"
    );
    let p = projects
        .create(serde_json::from_value(json!({
            "name":"work", "spend_limit":"100",
            "spend_reset_policy":{"type":"monthly","day":1,"time":"12:00","timezone":"UTC"}
        }))?)
        .await?;
    assert!(p.spend.next_reset_at.is_some());
    let tenant: String = sqlx::query_scalar("SELECT tenant_id FROM projects WHERE id=$1")
        .bind(&p.id)
        .fetch_one(db.pool().primary())
        .await?;
    assert_eq!(tenant, "default");
    let result = sqlx::query("UPDATE projects SET is_default=true WHERE id=$1")
        .bind(&p.id)
        .execute(db.pool().primary())
        .await;
    assert!(
        matches!(result,Err(sqlx::Error::Database(e)) if e.constraint()==Some("idx_projects_single_default"))
    );
    let p = projects
        .update(
            &p.id,
            UpdateProject {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(p.name, "renamed");
    sqlx::query("INSERT INTO projects(id,tenant_id,name) VALUES ($1,$2,$3)")
        .bind("other")
        .bind("other")
        .bind("elsewhere")
        .execute(db.pool().primary())
        .await?;
    assert_eq!(projects.list().await?.len(), 2);
    assert!(!projects.exists_by_name("elsewhere", None).await?);
    assert!(!projects.exists_by_name("elsewhere", Some(&p.id)).await?);
    let input: CreateApiKey =
        serde_json::from_value(json!({"name":"Personal","project_id":p.id,"rpm_limit":17}))?;
    let key = keys.create(Some("user"), input.clone()).await?;
    let conflict = keys
        .create(
            None,
            CreateApiKey {
                name: " PERSONAL ".into(),
                ..input
            },
        )
        .await
        .err()
        .context("expected duplicate key name")?;
    assert!(
        matches!(conflict.downcast_ref::<DbError>(),Some(DbError::UniqueViolation{constraint:Some(c),..}) if c=="idx_api_keys_project_name_lower")
    );
    assert!(keys.exists_by_name(&p.id, "personal", None).await?);
    assert!(
        !keys
            .exists_by_name(&p.id, "personal", Some(&key.id))
            .await?
    );
    assert!(keys.exists_by_key(&key.token, None).await?);
    assert!(!keys.exists_by_key(&key.token, Some(&key.id)).await?);
    assert_eq!(
        keys.get(&key.id).await?.context("created key")?.project_id,
        p.id
    );
    projects
        .update_feature_overrides(&p.id, json!({"a":true}))
        .await?;
    assert_eq!(
        access
            .find_project_by_id(&p.id)
            .await?
            .context("project")?
            .feature_overrides_json,
        json!({"a":true})
    );
    sqlx::query("INSERT INTO models(id,model_id) VALUES ($1,$1)")
        .bind("model")
        .execute(db.pool().primary())
        .await?;
    projects
        .update(
            &p.id,
            UpdateProject {
                allow_all_models: Some(false),
                model_ids: Some(vec!["model".into()]),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(access.project_model_ids(&p.id).await?, ["model"]);
    assert_eq!(access.list_bound_model_ids(&key.id).await?, ["model"]);
    assert!(access.model_access_allowed(&key.id, "model").await?);
    assert!(!access.model_access_allowed(&key.id, "other").await?);
    assert_eq!(
        keys.query_keys(Some(&p.id), "person", Some(1), 0).await?.1,
        1
    );
    assert_eq!(
        projects.get(&p.id).await?.context("project")?.api_key_count,
        1
    );
    // PG 18 插入缺失父行报 23503，删除已引用父行的 RESTRICT 报 23001。
    let missing = keys
        .create(
            None,
            CreateApiKey {
                name: "missing".into(),
                project_id: Some("absent".into()),
                ..Default::default()
            },
        )
        .await
        .err()
        .context("expected missing project")?;
    assert!(
        matches!(missing.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="api_keys_project_id_fkey")
    );
    let blocked = projects.delete(&p.id).await.unwrap_err();
    assert!(
        matches!(blocked.downcast_ref::<DbError>(),Some(DbError::ForeignKeyViolation{constraint:Some(c),..}) if c=="api_keys_project_id_fkey")
    );
    let found = access.find_api_key(&key.token).await?.context("key")?;
    let scope = views.get_api_key_scope(&key.id).await?.context("scope")?;
    assert_eq!(found.id, scope.key_id);
    assert_eq!(found.owner_user_id, scope.owner_user_id);
    assert!(scope.is_active_at(chrono::Utc::now()));
    keys.update(
        &key.id,
        UpdateApiKey {
            expires_at: Some(Some("2001-01-01T08:00:00+08:00".into())),
            ..Default::default()
        },
    )
    .await?;
    let expired = access.find_api_key(&key.token).await?.context("expired")?;
    assert_eq!(expired.expires_at.as_deref(), Some("2001-01-01 00:00:00"));
    assert!(
        !views
            .get_api_key_scope(&key.id)
            .await?
            .context("scope")?
            .is_active_at(chrono::Utc::now())
    );
    keys.update(
        &key.id,
        UpdateApiKey {
            expires_at: Some(None),
            is_enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;
    assert!(
        !access
            .find_api_key(&key.token)
            .await?
            .context("disabled")?
            .is_enabled
    );
    assert!(
        !views
            .get_api_key_scope(&key.id)
            .await?
            .context("scope")?
            .key_is_enabled
    );
    keys.delete(&key.id).await?;
    assert!(access.find_api_key(&key.token).await?.is_none());
    projects.delete(&p.id).await?;
    assert!(projects.get(&p.id).await?.is_none());
    let remaining: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM spend_ledgers WHERE owner_kind=2 AND owner_id=$1)",
    )
    .bind(&p.id)
    .fetch_one(db.pool().primary())
    .await?;
    assert!(!remaining);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn oauth_binding_replaces_old_refresh_lease() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key,auth_mode) VALUES ($1,$1,'test','https://example.invalid','','oauth')").bind("p").execute(db.pool().primary()).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let oauth = store.oauth_credentials();
    let input = || UpsertOAuthCredential {
        access_token: uuid::Uuid::new_v4().to_string(),
        scopes: Some(json!(["read"]).to_string()),
        meta: Some(json!({"env":"test"}).to_string()),
        expires_at: Some("2001-01-01T00:00:00Z".into()),
        ..Default::default()
    };
    let first = oauth.upsert("p", input()).await?;
    let lease = oauth
        .try_begin_refresh("p", first.status_version)
        .await?
        .context("lease")?;
    assert!(
        oauth
            .try_begin_refresh("p", first.status_version)
            .await?
            .is_none()
    );
    let second = oauth.upsert("p", input()).await?;
    assert!(first.connection_id != second.connection_id);
    let stale = oauth
        .complete_refresh("p", lease.status_version, input())
        .await
        .err()
        .context("expected stale lease")?;
    assert_eq!(
        stale.to_string(),
        "credential refresh lease is no longer current"
    );
    assert_eq!(
        oauth
            .list_for_providers(&["p".into(), "p".into()])
            .await?
            .len(),
        1
    );
    assert_eq!(
        oauth.list_expiring(std::time::Duration::ZERO).await?.len(),
        1
    );
    assert_eq!(oauth.get("p").await?.context("binding")?.status_version, 2);
    let lease = oauth
        .try_begin_refresh("p", 2)
        .await?
        .context("new lease")?;
    let saved = oauth
        .complete_refresh("p", lease.status_version, input())
        .await?;
    assert!(saved.connection_id == second.connection_id);
    assert_eq!(saved.status_version, 4);
    let lease = oauth.try_begin_refresh("p", 4).await?.context("cancel")?;
    assert!(oauth.cancel_refresh("p", lease.status_version).await?);
    let lease = oauth.try_begin_refresh("p", 6).await?.context("failure")?;
    assert!(
        oauth
            .fail_refresh("p", lease.status_version, "offline")
            .await?
    );
    assert_eq!(oauth.get("p").await?.context("failed")?.status, "error");
    oauth.try_begin_refresh("p", 8).await?.context("stale")?;
    sqlx::query("UPDATE provider_oauth_credentials SET updated_at=now()-interval '2 hours' WHERE provider_id=$1").bind("p").execute(db.pool().primary()).await?;
    assert_eq!(
        oauth
            .recover_stale_refreshing(std::time::Duration::from_secs(3600))
            .await?,
        1
    );
    assert_eq!(
        oauth.get("p").await?.context("recovered")?.status,
        "connected"
    );
    oauth.delete("p").await?;
    assert!(oauth.get("p").await?.is_none());
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn rpm_conflicts_and_structured_constraint_errors() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    let keys = store.api_keys();
    keys.set_user_rpm_limit("u", Some(1), None).await?;
    let (a, b) = tokio::join!(
        keys.set_user_rpm_limit("u", Some(2), Some(1)),
        keys.set_user_rpm_limit("u", Some(3), Some(1))
    );
    let (expected, err) = match (a, b) {
        (Ok(()), Err(e)) => (2, e),
        (Err(e), Ok(())) => (3, e),
        _ => anyhow::bail!("expected one RPM winner"),
    };
    assert_eq!(err.to_string(), "RPM write conflict");
    assert_eq!(keys.user_rpm_limit("u").await?, Some(expected));
    let check = keys
        .set_user_rpm_limit("bad", Some(0), None)
        .await
        .unwrap_err();
    assert!(
        matches!(check.downcast_ref::<DbError>(),Some(DbError::CheckViolation{constraint:Some(c),..}) if c=="user_rpm_limits_rpm_limit_check")
    );
    // 仅在隔离库收紧此列，验证 Store 对 23502 的结构化映射。
    sqlx::query("ALTER TABLE user_rpm_limits ALTER COLUMN rpm_limit SET NOT NULL")
        .execute(db.pool().primary())
        .await?;
    let null = keys
        .set_user_rpm_limit("bad", None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(null.downcast_ref::<DbError>(),Some(DbError::NotNullViolation{column:Some(c),..}) if c=="rpm_limit")
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "requires PG 18"]
async fn settings_and_bootstrap() -> anyhow::Result<()> {
    let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = Pg18DomainStore::new(db.pool().clone());
    for _ in 0..2 {
        store.bootstrap().await?;
        let status = store.health().await?;
        assert!(status.can_connect && status.schema_compatible && status.writable);
    }
    let store = store.settings();
    let (a, b) = tokio::try_join!(
        store.get_or_insert("race", "a"),
        store.get_or_insert("race", "b")
    )?;
    assert_eq!(a, b);
    assert!(matches!(a.as_str(), "a" | "b"));
    assert_eq!(store.get("a").await?, None);
    assert_eq!(store.get_or_insert("a", "first").await?, "first");
    store.set("a", "second").await?;
    assert!(
        !store
            .compare_and_set("a", Some("first"), "stale", None)
            .await?
    );
    assert!(
        store
            .publish_revision("a", Some("second"), "3", &[("b", "x"), ("c", "y")])
            .await?
    );
    assert_eq!(store.get("b").await?.as_deref(), Some("x"));
    assert!(
        store
            .compare_and_set("a", Some("3"), "4", Some(("b", None)))
            .await?
    );
    assert_eq!(store.get("b").await?, None);
    assert_eq!(store.increment_u64("a").await?, 5);
    db.cleanup().await
}
