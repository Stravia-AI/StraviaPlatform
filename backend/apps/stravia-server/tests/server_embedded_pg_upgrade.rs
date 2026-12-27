//! 只使用独立临时目录，真实 SQLite WAL 与 PostgreSQL 18 进程。
#![cfg(unix)]
mod upgrade_support;
use anyhow::{Context, Result};
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use stravia_core::data_paths::{DataPaths, sqlite_sidecar};
use stravia_server::start_http_server;
use stravia_worker::crypto::sha256_hex;
use tokio::{process::Command, time::timeout};
use upgrade_support::{failure, host, legacy, output, redacted, startup};

fn prepare(root: &Path, configured: bool) -> Result<()> {
    let paths = DataPaths::new(root);
    paths.prepare()?;
    fs::create_dir_all(paths.database_dir())?;
    if configured {
        fs::write(paths.server_config(), "[database]\nbackend='sqlite'\n")?;
    }
    Ok(())
}

fn hashes(root: &Path) -> Result<[String; 2]> {
    let db = DataPaths::new(root).database();
    Ok([
        sha256_hex(&fs::read(&db)?),
        sha256_hex(&fs::read(sqlite_sidecar(&db, "-wal"))?),
    ])
}

fn published(root: &Path) -> Result<()> {
    let text = fs::read_to_string(root.join("pg-state.json"))?;
    redacted(&text);
    let state: Value = serde_json::from_str(&text)?;
    let migration = &state["migration_from_sqlite"];
    assert_eq!(migration["status"], "completed");
    assert_eq!(
        migration["backup_sha256"],
        sha256_hex(&fs::read(root.join("stravia.db.v1.bak"))?)
    );
    assert_eq!(
        fs::read_to_string(root.join("pg-data/18/PG_VERSION"))?.trim(),
        "18"
    );
    for dir in ["pg-data", "pg-data/18", "pg-run"] {
        assert_eq!(
            fs::metadata(root.join(dir))?.permissions().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(fs::read_dir(root.join("pg-data"))?.count(), 1);
    assert!(!root.join("pg-data/18/postmaster.pid").exists());
    assert!(!root.join("pg-run/.s.PGSQL.5432").exists());
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn missing_config_wal_upgrade_is_observable_and_never_handed_to_v1() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    prepare(root, false)?;
    let source = legacy(root).await?;
    let before = hashes(root)?;
    let mut app = startup(root)?;
    let server = start_http_server(("127.0.0.1", 0), app.router()).await?;
    let base = format!("http://{}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;
    let observe = async {
        let events = client
            .get(format!("{base}/api/v1/startup/events"))
            .send()
            .await?;
        loop {
            let response = client.get(format!("{base}/healthz")).send().await?;
            assert_eq!(response.status(), 200);
            let body = response.json::<Value>().await?;
            if body["status"] == "migrating"
                && body["phase"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("upgrade_"))
            {
                break;
            }
        }
        assert_eq!(
            client.get(format!("{base}/readyz")).send().await?.status(),
            503
        );
        let text = events.text().await?;
        redacted(&text);
        assert!(text.contains("upgrade_") && text.contains("failed"));
        Ok::<_, anyhow::Error>(())
    };
    let (result, observed) = timeout(Duration::from_secs(120), async {
        tokio::join!(app.prepare(), observe)
    })
    .await?;
    let error = result.expect_err("v1 must not open v2");
    assert!(error.to_string().contains("refusing v1 Gateway"), "{error}");
    observed?;
    server.shutdown().await?;
    app.shutdown().await;
    published(root)?;
    let state = fs::read(root.join("pg-state.json"))?;
    failure(root, "refusing v1 Gateway").await?;
    assert!(state == fs::read(root.join("pg-state.json"))?);
    assert!(!DataPaths::new(root).server_config().exists());
    assert_eq!(before, hashes(root)?);
    source.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn sigterm_reaps_staging_then_restart_retries_once() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    prepare(root, true)?;
    let source = legacy(root).await?;
    let before = hashes(root)?;
    let mut child = host(root)?;
    let pid = timeout(Duration::from_secs(45), async {
        loop {
            anyhow::ensure!(child.try_wait()?.is_none(), "server quit before staging");
            if let Ok(text) = fs::read_to_string(root.join("pg-run/.s.PGSQL.5432.lock"))
                && let Some(pid) = text.lines().next().and_then(|p| p.parse::<u32>().ok())
            {
                return Ok::<_, anyhow::Error>(pid);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(child.id().context("missing pid")?.to_string())
            .status()
            .await?
            .success()
    );
    let logs = output(child).await?;
    assert!(logs.contains("cancelled"));
    assert!(!root.join("pg-state.json").exists());
    assert!(!root.join("pg-data/18").exists());
    assert!(!root.join("pg-run/.s.PGSQL.5432").exists());
    assert!(
        !Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .output()
            .await?
            .status
            .success()
    );
    assert_eq!(before, hashes(root)?);
    let logs = output(host(root)?).await?;
    assert!(logs.contains("refusing v1 Gateway"));
    published(root)?;
    assert_eq!(before, hashes(root)?);
    source.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn long_socket_and_dirty_data_preserve_source() -> Result<()> {
    for long in [true, false] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join(if long {
            "x".repeat(110)
        } else {
            "short".into()
        });
        prepare(&root, true)?;
        let source = legacy(&root).await?;
        if !long {
            sqlx::raw_sql("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','private-row-marker','openai','','');
        INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis,created_at) VALUES ('a','p',1706745600000,'payg','2024-02-01T00:00:00Z'),('b','p',1706745600000,'payg','2024-02-01T00:00:01Z')").execute(&source).await?;
        }
        let before = hashes(&root)?;
        failure(
            &root,
            if long {
                "shorten --data-dir or use external PostgreSQL 18"
            } else {
                "repair source data"
            },
        )
        .await?;
        assert_eq!(before, hashes(&root)?);
        assert!(!root.join("pg-data/18").exists());
        assert!(!root.join("pg-state.json").exists());
        for report in fs::read_dir(DataPaths::new(&root).diagnostics())? {
            redacted(&fs::read_to_string(report?.path())?);
        }
        source.close().await;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18) and sparse files"]
async fn insufficient_space_never_stages() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    prepare(root, true)?;
    let paths = DataPaths::new(root);
    let free = rustix::fs::statvfs(root)?;
    let size = free.f_bavail * free.f_frsize / 2 + 1;
    fs::File::create_new(paths.database())?.set_len(size)?;
    failure(root, "Insufficient space").await?;
    assert_eq!(fs::metadata(paths.database())?.len(), size);
    assert_eq!(fs::read_dir(paths.database_dir())?.count(), 1);
    assert!(!root.join("stravia.db.v1.bak").exists());
    assert!(!root.join("pg-state.json").exists());
    Ok(())
}
