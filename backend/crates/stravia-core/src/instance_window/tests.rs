use super::*;
use crate::{migrations, startup_progress, test_support};
use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::Instant,
};

#[test]
fn free_window_limit_contract() {
    assert_eq!(LIMIT, 10_000);
}

#[test]
fn default_free_window_mode_contract() {
    assert_eq!(DEFAULT_FREE_WINDOW_MODE, FreeWindowMode::CountOnly);
}

#[tokio::test]
async fn invalid_instance_window_mode_prevents_startup() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let result = Gateway::prepare(crate::config::GatewayConfig {
        data_dir: dir.path().join("data"),
        test_instance_window_mode: Some("invalid"),
        ..Default::default()
    })
    .await;
    assert!(
        result
            .err()
            .expect("invalid mode must reject startup")
            .to_string()
            .contains(MODE_ENV)
    );
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(())
}

#[tokio::test]
async fn count_only_preserves_free_policy_and_history_for_enforcement() -> anyhow::Result<()> {
    let pool = test_support::migrated_sqlite_pool().await?;
    let open = |mode| Window::new("local".into(), Some(pool.clone()), None, mode);
    let mut window = open(FreeWindowMode::CountOnly);
    let calls = Arc::new(AtomicI64::new(0));
    let seen = calls.clone();
    window.policy = Box::new(move |_, _| {
        seen.fetch_add(1, Ordering::Relaxed);
        true
    });
    let cap = i64::try_from(LIMIT)?;
    let start = chrono::Utc::now().timestamp_millis() - 60_000;
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO instance_window_counts VALUES ('local',$1,1),('local',$2,2),('local',$3,$4)",
    )
    .bind(start)
    .bind(start + 1)
    .bind(start + 2)
    .bind(cap - 1)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    window.admit().await?;
    window.check().await?;
    assert!(!window.admit_if(|| false).await?);
    window.admit().await?;
    let status = window.status().await?;
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    assert_eq!(status.total, cap + 1);
    assert_eq!(
        (
            status.limit,
            status.available,
            status.earliest_release_at_ms
        ),
        (None, None, None)
    );

    let enforced = open(FreeWindowMode::Enforce);
    let release = start + 1 + WINDOW_MS;
    assert!(
        matches!(enforced.admit().await, Err(WindowError::Exhausted { at_ms, .. }) if at_ms == release)
    );
    for n in [1_i64, 2] {
        let mut tx = pool.begin_write().await?;
        sqlx::query("UPDATE instance_window_counts SET started_at_ms=$1 WHERE cumulative=$1")
            .bind(n)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert_eq!(enforced.status().await?.available, Some(n - 1));
    }
    enforced.admit().await?;
    assert_eq!(enforced.status().await?.total, cap);
    Ok(())
}

// 从上版真实迁移前缀升级，制造中途 DDL 冲突；两库都必须回滚，恢复后不扫描旧业务数据。
macro_rules! upgrade {
    ($pool:expr, $migrate:ident, $through:ident) => {{
        let pool = $pool;
        migrations::$through(pool, Some(107)).await?;
        let start = chrono::Utc::now().timestamp_millis() - 3_600_000;
        sqlx::query("INSERT INTO instance_window_clock VALUES ('local',$1)").bind(start + 10_000).execute(pool).await?;
        // 第一笔、同毫秒两笔、不同毫秒的其余记录；三个旧状态都要转入，过期记录不得复活。
        sqlx::query("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<9999), \
            times AS (SELECT n, CAST($1 AS BIGINT) + CASE WHEN n=3 THEN 2 ELSE n END AS t FROM numbers) \
            INSERT INTO instance_window_requests(operation_id,instance_id,generation,started_at_ms,expires_at_ms,state) \
            SELECT CAST(n AS TEXT),'local','old',t,t+86400000, \
            CASE n WHEN 1 THEN 'dispatched' WHEN 2 THEN 'review' ELSE 'charged' END FROM times")
            .bind(start).execute(pool).await?;
        sqlx::query("INSERT INTO instance_window_requests VALUES ('old','local','old',0,86400000,'charged','proof')").execute(pool).await?;
        sqlx::query("INSERT INTO instance_window_publications VALUES ('marker','1')").execute(pool).await?;
        sqlx::query("CREATE TABLE instance_window_sequence(conflict TEXT)").execute(pool).await?;
        assert!(migrations::$migrate(pool, None).await.is_err());
        let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version=108").fetch_one(pool).await?;
        assert_eq!(applied, 0);
        sqlx::query("DROP TABLE instance_window_sequence").execute(pool).await?;
        let progress = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let observed = progress.clone();
        let migration_start = Instant::now();
        startup_progress::observe_startup(
            move |event| observed.lock().push(event),
            migrations::$migrate(pool, None),
        )
        .await?;
        let ddl = migration_start.elapsed();
        let reopen = Instant::now();
        migrations::$migrate(pool, None).await?;
        eprintln!(
            "{} 107->108: {ddl:?}, reopen: {:?}, pool connections: {}",
            stringify!($migrate),
            reopen.elapsed(),
            pool.size()
        );
        let history: i64 = sqlx::query_scalar("SELECT count(*) FROM instance_window_requests").fetch_one(pool).await?;
        assert_eq!(history, 10_000);
        sqlx::query("INSERT INTO history_markers(reference,principal,kind,activity,tool_id,call_payload,execution_state,execution_deadline,created_at,updated_at) VALUES ('marker','local','platform','tool','task','{}','running',1,0,0)").execute(pool).await?;
        sqlx::query("UPDATE history_markers SET execution_state='completed' WHERE reference='marker'").execute(pool).await?;
        let state: String = sqlx::query_scalar("SELECT state FROM instance_window_requests JOIN instance_window_publications USING (operation_id) WHERE marker_reference='marker'").fetch_one(pool).await?;
        assert_eq!(state, "dispatched");
        let events = progress.lock();
        for phase in ["schema_migrations", "migration_verify"] {
            assert!(
                events
                    .iter()
                    .any(|event| event.phase == phase && event.total.is_none())
            );
        }
        start
    }};
}

async fn pg_waiter(lock: &mut sqlx::WriteTransaction<sqlx::Postgres>) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))")
                .fetch_one(&mut **lock).await?;
            if blocked { return Ok::<_, sqlx::Error>(()); }
        }
    }).await??;
    Ok(())
}

macro_rules! wait_for_writer {
    (postgres, $peer:expr, $lock:ident) => { pg_waiter(&mut $lock) };
    (sqlite, $peer:expr, $lock:ident) => {{
        // 只有一个写连接，禁用取用 ping。下一条 SQLite VM 语句就是 BEGIN IMMEDIATE。
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let mut conn = $peer.acquire().await?;
        conn.lock_handle().await?.set_progress_handler(1, move || {
            signal.notify_one();
            true
        });
        drop(conn);
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), started.notified()).await?;
            Ok::<_, anyhow::Error>(())
        }
    }};
}

// 第一池持有写锁，第二池在授权有效时开始等待。准入和管理读取都必须在拿到锁后
// 才取样；检查传给宿主、持久时钟、入账三者的精确毫秒，而不只是最终布尔值。
macro_rules! ledger {
    ($pool:expr, $a:ident, $b:ident, $backend:ident, $peer:expr, $clock:literal, $start:expr) => {{
        let pool = $pool;
        let first = $start + 1 + WINDOW_MS;
        let before = $a.status().await?;
        assert_eq!((before.total, before.available, before.earliest_release_at_ms), (9999, Some(1), Some(first)));
        let timer = Instant::now();
        let (left, right) = tokio::join!($a.check(), $b.check());
        left?;
        right?;
        eprintln!("{} two prechecks: {:?}", stringify!($backend), timer.elapsed());
        assert_eq!($a.status().await?.available, Some(1));
        let timer = Instant::now();
        let results = tokio::join!($a.admit(), $b.admit());
        eprintln!("{} contended slot: {:?}", stringify!($backend),timer.elapsed());
        let err = match results {
            (Ok(()),Err(e)) | (Err(e),Ok(())) => e,
            _ => panic!("exactly one root must enter"),
        };
        assert!(matches!(err, WindowError::Exhausted {at_ms,..} if at_ms==first));
        assert!(matches!($a.check().await, Err(WindowError::Exhausted { .. })));
        // 不限时通过准备，在正式受理之前降级。不能凭预检结果派发或入账。
        $b.policy = Box::new(|_, _| false);
        $b.check().await?;
        $b.policy = Box::new(|_, _| true);
        assert!(matches!($b.admit().await, Err(WindowError::Exhausted { .. })));
        assert_eq!($a.status().await?.total, LIMIT as i64);
        $b.policy = Box::new(|_, _| false);
        $b.admit().await?;
        let paid = $b.status().await?;
        assert_eq!((paid.total,paid.available,paid.limit,paid.earliest_release_at_ms),(10001,None,None,None));
        let free = $a.status().await?;
        assert_eq!((free.total,free.available,free.earliest_release_at_ms),(10001,Some(0),Some(first+1)));
        assert!(matches!($a.admit().await, Err(WindowError::Exhausted {at_ms,..}) if at_ms==first+1));
        // 第一笔到期仍然已满，随后第二、三笔一起到期。
        sqlx::query("UPDATE instance_window_counts SET started_at_ms=1 WHERE cumulative=2").execute(pool).await?;
        assert_eq!($a.status().await?.available, Some(0));
        sqlx::query("UPDATE instance_window_counts SET started_at_ms=2 WHERE cumulative=4").execute(pool).await?;
        let recovered = $a.status().await?;
        assert_eq!((recovered.available,recovered.earliest_release_at_ms),(Some(2),Some(first+3)));
        let samples = Arc::new(parking_lot::Mutex::new(Vec::new()));
        for read in [false, true] {
            let mut lock = pool.begin_write().await?;
            sqlx::query("UPDATE instance_window_clock SET last_at_ms=last_at_ms WHERE instance_id='local'")
                .execute(&mut *lock).await?;
            let cutoff = Arc::new(AtomicI64::new(i64::MAX));
            let expiry = cutoff.clone();
            let seen = samples.clone();
            $b.policy = Box::new(move |id, at_ms| {
                assert_eq!(id, "local");
                seen.lock().push(at_ms);
                at_ms >= expiry.load(Ordering::Acquire)
            });
            let probe = async {
                if read {
                    assert_eq!($b.status().await?.limit,Some(LIMIT as i64));
                    Ok::<_, WindowError>(())
                } else {
                    $b.admit().await
                }
            };
            tokio::pin!(probe);
            // 等待锁的事实来自数据库，不把超时当作阻塞的证据。等候期间令授权截止。
            tokio::select! {
                biased;
                _ = &mut probe => panic!("the writer ran through a held lock"),
                blocked = wait_for_writer!($backend, $peer, lock) => blocked?,
            }
            assert!(samples.lock().is_empty());
            let boundary: i64 = sqlx::query_scalar($clock).fetch_one(&mut *lock).await?;
            cutoff.store(boundary, Ordering::Release);
            lock.commit().await?;
            probe.await?;
            let persisted: i64 = sqlx::query_scalar("SELECT last_at_ms FROM instance_window_clock WHERE instance_id='local'").fetch_one(pool).await?;
            assert!(persisted >= boundary);
            {
                let mut seen = samples.lock();
                assert_eq!(seen.as_slice(), [persisted]);
                seen.clear();
            }
            if !read {
                let latest: i64 = sqlx::query_scalar("SELECT MAX(started_at_ms) FROM instance_window_counts").fetch_one(pool).await?;
                assert_eq!(latest,persisted);
            }
        }
        $b.policy = Box::new(|_, _| false);
        sqlx::query("ALTER TABLE instance_window_counts RENAME TO unavailable_counts").execute(pool).await?;
        assert_eq!($a.admit().await, Err(WindowError::Unavailable));
        assert_eq!($b.admit().await, Err(WindowError::Unavailable));
        assert!(matches!($b.status().await, Err(WindowError::Unavailable)));
        sqlx::query("ALTER TABLE unavailable_counts RENAME TO instance_window_counts").execute(pool).await?;
        assert_eq!($a.status().await?.total, 9999);
        // 把已过期前缀扩到回收批次以上，下一笔跨过清扫边界。基点必须保留，不能多算。
        sqlx::query("UPDATE instance_window_counts SET started_at_ms=started_at_ms-86400000 WHERE started_at_ms>2").execute(pool).await?;
        sqlx::query("INSERT INTO instance_window_counts VALUES ('local',$1,10111)")
            .bind($start + 20_000).execute(pool).await?;
        let remaining = $a.status().await?.total;
        assert_eq!(remaining, 108);
        $a.admit().await?;
        assert_eq!($b.status().await?.total, 109);
        sqlx::query("UPDATE instance_window_clock SET last_at_ms=last_at_ms+86400000").execute(pool).await?;
        assert_eq!($a.admit().await,Err(WindowError::Clock));
        assert_eq!($b.admit().await,Err(WindowError::Clock));
        assert!(matches!($b.status().await,Err(WindowError::Clock)));
    }};
}

#[tokio::test]
async fn instance_window_pins_before_sampling_and_rolls_back_on_failure() -> anyhow::Result<()> {
    use crate::{GatewayExtensionFactory, GatewayExtensions};
    use std::sync::OnceLock;

    #[derive(Default)]
    struct Factory(OnceLock<Arc<str>>, Option<usize>);
    #[async_trait::async_trait]
    impl GatewayExtensionFactory for Factory {
        async fn prepare_extensions(&self, gateway: &Gateway) -> anyhow::Result<()> {
            if let Some(capacity) = self.1 {
                assert_eq!(
                    gateway
                        .worker_connection_registry
                        .config()
                        .outbound_queue_capacity,
                    capacity
                );
            }
            let id = gateway
                .storage
                .settings()
                .get(stravia_worker::INSTANCE_ID_KEY)
                .await?;
            assert_eq!(id.as_deref(), Some(gateway.instance_id()));
            self.0.set(gateway.instance_id.clone()).unwrap();
            Ok(())
        }

        fn build_extensions(&self, gateway: &Gateway) -> GatewayExtensions {
            let id = self.0.get().expect("prepared before build");
            assert_eq!(id.as_ref(), gateway.instance_id());
            GatewayExtensions {
                window_policy_provider: Some(Arc::new(Provider(id.clone()))),
                ..Default::default()
            }
        }
    }

    struct Provider(Arc<str>);
    #[async_trait::async_trait]
    impl WindowPolicyProvider for Provider {
        async fn pin_policy_tx(
            &self,
            tx: WindowPolicyTx<'_>,
            instance_id: &str,
        ) -> Result<PinnedWindowPolicy, WindowError> {
            assert_eq!(self.0.as_ref(), instance_id);
            let WindowPolicyTx::Sqlite(tx) = tx else {
                unreachable!()
            };
            let previous: Option<i64> = sqlx::query_scalar(
                "SELECT last_at_ms FROM instance_window_clock WHERE instance_id=$1",
            )
            .bind(instance_id)
            .fetch_optional(&mut **tx)
            .await?;
            if previous.is_some() {
                sqlx::query("DELETE FROM instance_window_counts WHERE instance_id=$1")
                    .bind(instance_id)
                    .execute(&mut **tx)
                    .await?;
                // 策略不能伪造账本已满或提供未经校验的恢复时刻。
                return Err(WindowError::Exhausted {
                    at_ms: 0,
                    retry_after: 1,
                });
            }
            let sampled: i64 =
                sqlx::query_scalar("SELECT CAST(round(unixepoch('subsec')*1000) AS INTEGER)")
                    .fetch_one(&mut **tx)
                    .await?;
            Ok(Box::new(move |now| {
                assert!(now >= sampled);
                false
            }))
        }
    }

    let dir = tempfile::tempdir()?;
    let config = crate::config::GatewayConfig {
        test_instance_window_mode: Some("count-only"),
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    for builder in [false, true] {
        let factory = Arc::new(Factory(OnceLock::new(), builder.then_some(7)));
        let mut gateway = if builder {
            Gateway::builder(config.clone())
                .worker_control_plane_config(stravia_worker::WorkerControlPlaneConfig {
                    outbound_queue_capacity: 7,
                    ..Default::default()
                })
                .extension_factory(factory)
                .build()
                .await?
        } else {
            Gateway::prepare(config.clone())
                .await?
                .start_with_extensions(Some(factory))
                .await?
        };
        gateway.set_instance_window_policy(|_, _| panic!("cannot fall back to router policy"));
        let pool = gateway._sqlite_pool.as_ref().unwrap();
        let plain = Window::new(
            gateway.instance_id.clone(),
            Some(pool.clone()),
            None,
            FreeWindowMode::Enforce,
        );
        if !builder {
            gateway.instance_window.admit().await?;
        }
        assert_eq!(
            gateway.instance_window.admit().await,
            Err(WindowError::Unavailable)
        );
        assert!(matches!(
            gateway.instance_window_status().await,
            Err(WindowError::Unavailable)
        ));
        assert_eq!(plain.status().await?.total, 1);
        gateway.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn instance_window_policy_is_local_to_each_router() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut gateway = Gateway::new(crate::config::GatewayConfig {
        test_instance_window_mode: Some("enforce"),
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    gateway.set_instance_window_policy(|_, _| false);
    let paid = gateway.clone();
    gateway.set_instance_window_policy(|_, _| true);
    let free = gateway.clone();
    assert_eq!(paid.instance_window_status().await?.limit, None);
    assert_eq!(
        free.instance_window_status().await?.limit,
        Some(LIMIT as i64)
    );
    paid.instance_window.admit().await?;
    assert_eq!(
        free.instance_window_status().await?.available,
        Some(LIMIT as i64 - 1)
    );
    free.instance_window.admit().await?;
    assert_eq!(paid.instance_window_status().await?.total, 2);
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_instance_window_upgrade_and_admission() -> anyhow::Result<()> {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gateway.db");
    test_support::seed_sqlite_file_through(&path, 106).await?;
    let open = || {
        SqlitePoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect_with(SqliteConnectOptions::new().filename(&path))
    };
    let pool = open().await?;
    let start = upgrade!(&pool, migrate_sqlite, migrate_sqlite_through);
    let a = Window::new(
        "local".into(),
        Some(pool.clone()),
        None,
        FreeWindowMode::Enforce,
    );
    let peer = open().await?;
    let mut b = Window::new(
        "local".into(),
        Some(peer.clone()),
        None,
        FreeWindowMode::Enforce,
    );
    ledger!(
        &pool,
        a,
        b,
        sqlite,
        peer,
        "SELECT CAST(round(unixepoch('subsec')*1000) AS INTEGER)",
        start
    );
    pool.close().await;
    assert_eq!(a.admit().await, Err(WindowError::Unavailable));
    Ok(())
}

#[tokio::test]
async fn postgres_instance_window_upgrade_and_admission() -> anyhow::Result<()> {
    let Ok(url) = std::env::var("DB_URL") else {
        return Ok(());
    };
    let isolated =
        test_support::IsolatedPostgresSchema::connect_through(&url, "request_window", 106, 4)
            .await?;
    let result: anyhow::Result<()> = async {
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
        let options: PgConnectOptions = url.parse()?;
        let open = || {
            PgPoolOptions::new().max_connections(2).connect_with(
                options
                    .clone()
                    .options([("search_path", isolated.schema())]),
            )
        };
        let pool = &open().await?;
        let start = upgrade!(pool, migrate_postgres, migrate_postgres_through);
        let a = Window::new(
            "local".into(),
            None,
            Some(pool.clone()),
            FreeWindowMode::Enforce,
        );
        let peer = open().await?;
        let mut b = Window::new(
            "local".into(),
            None,
            Some(peer.clone()),
            FreeWindowMode::Enforce,
        );
        ledger!(
            pool,
            a,
            b,
            postgres,
            peer,
            "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
            start
        );
        pool.close().await;
        assert_eq!(a.admit().await, Err(WindowError::Unavailable));
        Ok(())
    }
    .await;
    isolated.close().await?;
    result
}
