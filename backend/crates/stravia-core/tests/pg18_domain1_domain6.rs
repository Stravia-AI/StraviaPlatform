use anyhow::Context;
use serde_json::json;
use stravia_core::instance_window::{WindowError, store_pg18::Pg18Window};
use stravia_core::{
    db::models::{CreateApiKey, UpdateApiKey, UpdateProject, UpsertOAuthCredential},
    storage::{
        pg18::Pg18DomainStore,
        traits::{NewAdminIdentity, NewAdminSession, StorageBootstrap},
    },
    test_support::Pg18V2TestDb,
};
use stravia_runtime_contract::domain_view::CeApiKeyView;
use stravia_runtime_contract::usage::FreeWindowMode;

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
    assert_eq!(totals, vec![1250; 8]);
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
    sqlx::query("UPDATE instance_window_state SET last_clock_at=now()+interval '1 hour' WHERE instance_id=$1").bind("edge").execute(pool.primary()).await?;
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
    admin.revoke_session("one").await?;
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
    assert_eq!(projects.list().await?.len(), 2);
    let input: CreateApiKey =
        serde_json::from_value(json!({"name":"Personal","project_id":p.id,"rpm_limit":17}))?;
    let key = keys.create(Some("user"), input.clone()).await?;
    assert!(
        keys.create(
            None,
            CreateApiKey {
                name: " PERSONAL ".into(),
                ..input
            }
        )
        .await
        .is_err()
    );
    assert_eq!(
        keys.query_keys(Some(&p.id), "person", Some(1), 0).await?.1,
        1
    );
    assert_eq!(
        projects.get(&p.id).await?.context("project")?.api_key_count,
        1
    );
    assert!(projects.delete(&p.id).await.is_err());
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
    assert!(
        oauth
            .complete_refresh("p", lease.status_version, input())
            .await
            .is_err()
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
    oauth.delete("p").await?;
    assert!(oauth.get("p").await?.is_none());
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
