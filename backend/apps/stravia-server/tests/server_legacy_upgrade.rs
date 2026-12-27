//! 只用临时 PG 18 集群，验证导入后直接启动 v2。
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
mod upgrade_support;
use sqlx::Connection;
use std::{fs, path::Path, time::Duration};
use stravia_core::{
    config::GatewayConfig,
    data_paths::{DataPaths, sqlite_sidecar},
};
use stravia_db::test_harness::LocalPg18Cluster;
use stravia_server::start_http_server;
use tokio::{process::Command, time::timeout};
use upgrade_support::{failure, host_command, legacy, output, redacted, startup};

fn host(root: &Path) -> Result<tokio::process::Child> {
    host_command(root, Path::new(env!("CARGO_BIN_EXE_stravia-server")))
        .spawn()
        .map_err(Into::into)
}

type Pg = <sqlx::Postgres as sqlx::Database>::Connection;
const LOCK: i64 = i64::from_be_bytes(0xfdee_2353_6ff6_fdfdu64.to_be_bytes());

fn configure(root: &Path, cluster: &LocalPg18Cluster) -> Result<()> {
    let paths = DataPaths::new(root);
    paths.prepare()?;
    fs::create_dir_all(paths.database_dir())?;
    // 升级走直连，随后 Gateway 使用主池。
    fs::write(
        paths.server_config(),
        format!(
            "[database]\nbackend='postgres'\nurl='{0}'\ndirect_url='{0}&application_name=private-dsn-marker'\n",
            cluster.admin_url()
        ),
    )?;
    Ok(())
}

fn snapshot(root: &Path) -> Result<[Vec<u8>; 3]> {
    let paths = DataPaths::new(root);
    Ok([
        fs::read(paths.database())?,
        fs::read(sqlite_sidecar(&paths.database(), "-wal"))?,
        fs::read(paths.server_config())?,
    ])
}
async fn hold(cluster: &LocalPg18Cluster) -> Result<Pg> {
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(LOCK)
        .execute(&mut pg)
        .await?;
    Ok(pg)
}
async fn wait_for_replicas(pg: &mut Pg, n: i64) -> Result<()> {
    timeout(Duration::from_secs(30), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND NOT granted",
            )
            .fetch_one(&mut *pg)
            .await?;
            if waiting == n {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("replicas did not contend on the migration lock")??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn shared_volume_wal_upgrade_is_serialized_and_observable() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    configure(root, &cluster)?;
    let source = legacy(root).await?;
    let before = snapshot(root)?;
    let mut pg = hold(&cluster).await?;
    let mut first = startup(root)?;
    let mut second = startup(root)?;
    let server = start_http_server(("127.0.0.1", 0), first.router()).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let base = format!("http://{}", server.local_addr());
    let observe = async {
        wait_for_replicas(&mut pg, 2).await?;
        for (path, status) in [("healthz", 200), ("readyz", 503)] {
            let response = client.get(format!("{base}/{path}")).send().await?;
            assert_eq!(response.status(), status);
            assert_eq!(
                response.json::<Value>().await?,
                json!({"status":"migrating","phase":"upgrade_preflight"})
            );
        }
        let body = client
            .get(format!("{base}/api/v1/startup"))
            .send()
            .await?
            .text()
            .await?;
        redacted(&body);
        assert!(body.contains("upgrade_preflight"));
        let events = client
            .get(format!("{base}/api/v1/startup/events"))
            .send()
            .await?;
        pg.close().await?;
        let text = events.text().await?;
        redacted(&text);
        assert!(text.contains("upgrade_preflight") && text.contains("ready"));
        Ok::<_, anyhow::Error>(())
    };
    let (a, b, observed) = timeout(Duration::from_secs(120), async {
        tokio::join!(first.prepare(), second.prepare(), observe)
    })
    .await?;
    observed?;
    assert!(a?.is_some() && b?.is_some());
    assert_eq!(
        client.get(format!("{base}/healthz")).send().await?.status(),
        200
    );
    server.shutdown().await?;
    first.shutdown().await;
    second.shutdown().await;
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    let state: Value = serde_json::from_slice(&fs::read(root.join("pg-state.json"))?)?;
    let migration = &state["migration_from_sqlite"];
    assert_eq!(migration["status"], "completed");
    assert_eq!(migration["backup_file"], "stravia.db.v1.bak");
    assert!(migration["verified_at"].is_string());
    let sha: String = sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
        .bind(fs::read(root.join("stravia.db.v1.bak"))?)
        .fetch_one(&mut pg)
        .await?;
    assert_eq!(migration["backup_sha256"], sha);
    let counts: Vec<i64> = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_all(&mut pg)
        .await?;
    assert_eq!(counts, [7]);
    let clean: bool = sqlx::query_scalar(
        "SELECT to_regclass('_sqlx_migrations') IS NULL AND pg_try_advisory_lock($1)",
    )
    .bind(LOCK)
    .fetch_one(&mut pg)
    .await?;
    assert!(clean);
    assert!(before == snapshot(root)?);
    source.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn independent_hosts_verify_remote_completion_before_skipping() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    configure(a.path(), &cluster)?;
    configure(b.path(), &cluster)?;
    let source = legacy(a.path()).await?;
    for suffix in ["", "-wal", "-shm"] {
        fs::copy(
            sqlite_sidecar(&DataPaths::new(a.path()).database(), suffix),
            sqlite_sidecar(&DataPaths::new(b.path()).database(), suffix),
        )?;
    }
    let mut pg = hold(&cluster).await?;
    let mut one = startup(a.path())?;
    let mut two = startup(b.path())?;
    let release = async {
        wait_for_replicas(&mut pg, 2).await?;
        pg.close().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (first, second, ()) = tokio::try_join!(one.prepare(), two.prepare(), release)?;
    assert!(first.is_some() && second.is_some());
    one.shutdown().await;
    two.shutdown().await;
    let remote = if a.path().join("stravia.db.v1.bak").exists() {
        b.path()
    } else {
        a.path()
    };
    assert!(!remote.join("stravia.db.v1.bak").exists());
    let state: Value = serde_json::from_slice(&fs::read(remote.join("pg-state.json"))?)?;
    assert_eq!(state["migration_from_sqlite"]["verified_remote"], true);
    assert!(state["migration_from_sqlite"].get("backup_file").is_none());
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    sqlx::query("UPDATE instance_window_counts SET cumulative=8")
        .execute(&mut pg)
        .await?;
    let mut restart = startup(remote)?;
    assert!(restart.prepare().await?.is_some());
    restart.shutdown().await;
    let count: i64 = sqlx::query_scalar("SELECT cumulative FROM instance_window_counts")
        .fetch_one(&mut pg)
        .await?;
    assert_eq!(count, 8);
    source.close().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn sigterm_cancels_lock_wait_and_reports() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    configure(temp.path(), &cluster)?;
    let source = legacy(temp.path()).await?;
    let before = snapshot(temp.path())?;
    let mut pg = hold(&cluster).await?;
    let child = host(temp.path())?;
    wait_for_replicas(&mut pg, 1).await?;
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(child.id().context("missing pid")?.to_string())
            .status()
            .await?
            .success()
    );
    let logs = output(child).await?;
    assert!(logs.contains("cancelled") && logs.contains("migration-v2-report-"));
    assert!(before == snapshot(temp.path())?);
    pg.close().await?;
    source.close().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn sigterm_during_import_keeps_source_and_releases_session() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    configure(root, &cluster)?;
    let source = legacy(root).await?;
    let before = snapshot(root)?;
    // 持有 CE 基线锁作为确定性屏障：服务已持外层咨询锁并归档，但导入尚不能提交。
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(stravia_db::baseline::CE_MIGRATION_ADVISORY_LOCK_KEY)
        .execute(&mut pg)
        .await?;
    let child = host(root)?;
    wait_for_replicas(&mut pg, 1).await?;
    assert!(root.join("stravia.db.v1.bak").is_file());
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(child.id().context("missing pid")?.to_string())
            .status()
            .await?
            .success()
    );
    pg.close().await?;
    let logs = output(child).await?;
    assert!(logs.contains("cancelled") && logs.contains("migration-v2-report-"));
    assert!(before == snapshot(root)?);
    assert!(!root.join("pg-state.json").exists());
    let mut probe = Pg::connect(cluster.admin_url()).await?;
    let unlocked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(LOCK)
        .fetch_one(&mut probe)
        .await?;
    assert!(unlocked);
    source.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn preflight_rejections_preserve_data_and_redact_reports() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    configure(root, &cluster)?;
    let paths = DataPaths::new(root);
    let source = legacy(root).await?;
    sqlx::raw_sql("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','private-row-marker','openai','','');
        INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis,created_at) VALUES ('a','p',1706745600000,'payg','2024-02-01T00:00:00Z'),('b','p',1706745600000,'payg','2024-02-01T00:00:01Z')").execute(&source).await?;
    let before = snapshot(root)?;
    failure(root, "repair source data").await?;
    let reports = fs::read_dir(paths.diagnostics())?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(reports.len(), 1);
    let report = fs::read_to_string(reports[0].path())?;
    redacted(&report);
    assert!(report.contains("provider_cost_plans"));
    assert!(!root.join("pg-state.json").exists());
    fs::write(
        root.join("pg-state.json"),
        r#"{"migration_from_sqlite":{"status":"completed"}}"#,
    )?;
    failure(root, "Inconsistent").await?;
    fs::rename(
        root.join("pg-state.json"),
        root.join("completed-fixture.json"),
    )?;
    sqlx::raw_sql(
        "CREATE TABLE _sqlx_migrations(version bigint); CREATE TABLE untouched AS SELECT 42 AS id",
    )
    .execute(&mut pg)
    .await?;
    failure(root, "TargetNotEmpty").await?;
    let id: i32 = sqlx::query_scalar("SELECT id FROM untouched")
        .fetch_one(&mut pg)
        .await?;
    assert_eq!(id, 42);
    assert!(before == snapshot(root)?);
    source.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn bare_v2_ledger_never_proves_import_or_allows_v1() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let paths = DataPaths::new(root);
    configure(root, &cluster)?;
    let pool =
        stravia_db::DbPool::connect(stravia_db::PgPoolConfig::server(cluster.admin_url())).await?;
    stravia_db::apply_ce_baseline(&pool).await?;
    let mut fresh = startup(root)?;
    assert!(fresh.prepare().await?.is_some());
    fresh.shutdown().await;
    let orphan = paths
        .database_dir()
        .join(format!(".stravia-migrate-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&orphan)?;
    let source = legacy(root).await?;
    failure(root, "TargetNotEmpty").await?;
    assert!(!orphan.exists());
    assert!(!root.join("pg-state.json").exists());
    let clean:bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NULL AND NOT EXISTS (SELECT FROM instance_window_counts)").fetch_one(pool.primary()).await?;
    assert!(clean);
    source.close().await;
    Ok(())
}

async fn recovery_failure(root: &Path, expected: &str) -> Result<()> {
    let err = stravia_server::recover_admin_with_hook(
        &DataPaths::new(root).server_config(),
        GatewayConfig {
            data_dir: root.into(),
            ..Default::default()
        },
        None,
    )
    .await
    .expect_err("recovery must stop before credentials");
    let text = format!("{err:#}");
    redacted(&text);
    ensure!(text.contains(expected), "expected {expected}: {text}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn recovery_and_fresh_replicas_cannot_pollute_upgrade_target() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    configure(root, &cluster)?;
    let paths = DataPaths::new(root);
    fs::write(
        paths.server_config(),
        format!(
            "[database]\nbackend='postgres'\nurl='{}'\n",
            cluster.admin_url()
        ),
    )?;
    let mut pg = hold(&cluster).await?;
    let mut fresh = startup(root)?;
    tokio::select! {
        result = fresh.prepare() => panic!("replica did not wait: {:?}", result.err()),
        result = recovery_failure(root,"existing v2") => panic!("recovery did not wait: {result:?}"),
        result = wait_for_replicas(&mut pg, 2) => result?,
    }
    let empty: bool = sqlx::query_scalar("SELECT to_regclass('_stravia_migrations') IS NULL")
        .fetch_one(&mut pg)
        .await?;
    assert!(empty);
    fresh.shutdown().await;
    pg.close().await?;
    recovery_failure(root, "existing v2").await?;
    let source = legacy(root).await?;
    let before = snapshot(root)?;
    recovery_failure(root, "upgrade").await?;
    assert!(before == snapshot(root)?);
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM pg_class WHERE relnamespace='public'::regnamespace)",
    )
    .fetch_one(&mut pg)
    .await?;
    assert!(empty);
    fs::write(
        root.join("pg-state.json"),
        r#"{"migration_from_sqlite":{"status":"completed"}}"#,
    )?;
    fs::write(paths.server_config(), "[database]\nbackend='sqlite'\n")?;
    let before = snapshot(root)?;
    recovery_failure(root, "Existing PostgreSQL data").await?;
    assert!(before == snapshot(root)?);
    source.close().await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18) and sparse files"]
async fn insufficient_space_never_stages() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let temp = tempfile::tempdir()?;
    configure(temp.path(), &cluster)?;
    let paths = DataPaths::new(temp.path());
    let free = rustix::fs::statvfs(temp.path())?;
    fs::File::create(paths.database())?.set_len(free.f_bavail * free.f_frsize / 2 + 1)?;
    failure(temp.path(), "Insufficient space").await?;
    assert_eq!(fs::read_dir(paths.database_dir())?.count(), 1);
    assert!(!temp.path().join("stravia.db.v1.bak").exists());
    Ok(())
}
