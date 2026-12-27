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
use upgrade_support::{failure, host_command, legacy, output, redacted, startup};

// 临时前缀与 Cargo 产物同卷，硬链接避免为每个用例复制大体积服务端。
fn install(prefix: &Path, exe: &Path, name: &str) -> Result<std::path::PathBuf> {
    let bin = prefix.join("bin");
    fs::create_dir_all(&bin)?;
    let path = bin.join(name);
    fs::hard_link(exe, &path)?;
    Ok(path)
}

fn unbundled() -> Result<tempfile::TempDir> {
    let prefix = tempfile::tempdir_in(
        std::env::current_exe()?
            .parent()
            .context("test executable parent")?,
    )?;
    install(
        prefix.path(),
        Path::new(env!("CARGO_BIN_EXE_stravia-server")),
        "stravia-server",
    )?;
    Ok(prefix)
}

fn package() -> Result<tempfile::TempDir> {
    let prefix = unbundled()?;
    let bin = prefix.path().join("lib/stravia/pg18/bin");
    fs::create_dir_all(&bin)?;
    // Nix 的 initdb 依赖原安装目录；用普通可执行文件转发，不向服务进程传测试变量。
    std::os::unix::fs::symlink(
        std::env::var_os("STRAVIA_TEST_PG_BIN").context("test runtime")?,
        prefix.path().join("tools"),
    )?;
    for name in ["postgres", "pg_ctl", "initdb"] {
        let path = bin.join(name);
        fs::write(
            &path,
            "#!/bin/sh\nexec \"${0%/*}/../../../../tools/${0##*/}\" \"$@\"\n",
        )?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(prefix)
}

fn packaged_host(root: &Path, prefix: &Path) -> Command {
    let mut cmd = host_command(root, &prefix.join("bin/stravia-server"));
    cmd.env_remove("STRAVIA_TEST_PG_BIN");
    cmd
}

async fn recover(root: &Path, prefix: &Path, expected: &str) -> Result<()> {
    let logs = output(packaged_host(root, prefix).arg("recover-admin").spawn()?).await?;
    assert!(logs.contains(expected));
    Ok(())
}

#[tokio::test]
async fn default_binary_ignores_test_override_and_rejects_incomplete_packages() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    prepare(root, false)?;
    fs::write(DataPaths::new(root).database(), b"preserve")?;
    let evil = root.join("evil");
    fs::create_dir(&evil)?;
    for name in ["postgres", "pg_ctl", "initdb"] {
        let file = evil.join(name);
        fs::write(&file, "#!/bin/sh\ntouch unexpected-execution\nexit 1\n")?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    }
    // Cargo target 可能已由 prepare:pg-sidecar 准备运行时，缺包场景必须独立。
    let prefix = unbundled()?;
    let exe = prefix.path().join("bin/stravia-server");
    for value in [evil.as_path(), Path::new("")] {
        let text = output(
            host_command(root, &exe)
                .env("STRAVIA_TEST_PG_BIN", value)
                .spawn()?,
        )
        .await?;
        assert!(text.contains("has no database configuration"));
        assert!(!root.join("unexpected-execution").exists());
    }
    let tree = prefix.path().join("lib/stravia/pg18");
    fs::create_dir_all(&tree)?;
    for name in [None, Some("postgres"), Some("pg_ctl"), Some("initdb")] {
        if let Some(name) = name {
            fs::create_dir_all(tree.join("bin"))?;
            fs::write(tree.join("bin").join(name), b"non-executable")?;
        }
        let text = output(packaged_host(root, prefix.path()).spawn()?).await?;
        assert!(text.contains("Incomplete embedded PostgreSQL 18 runtime"));
    }
    Ok(())
}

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
    // 在隔离的随包布局运行真实探针与 SSE，不污染共享 target 或依赖固定端口。
    let exe = std::env::current_exe()?;
    if exe.file_name() != Some(std::ffi::OsStr::new("probe-test")) {
        let prefix = package()?;
        let probe = install(prefix.path(), &exe, "probe-test")?;
        let status = Command::new(probe)
            .env_remove("STRAVIA_TEST_PG_BIN")
            .args([
                "--ignored",
                "--exact",
                "missing_config_wal_upgrade_is_observable_and_never_handed_to_v1",
            ])
            .status()
            .await?;
        assert!(status.success());
        return Ok(());
    }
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
        assert!(text.contains("upgrade_") && text.contains("ready"));
        Ok::<_, anyhow::Error>(())
    };
    let (result, observed) = timeout(Duration::from_secs(120), async {
        tokio::join!(app.prepare(), observe)
    })
    .await?;
    assert!(result?.is_some());
    observed?;
    server.shutdown().await?;
    app.shutdown().await;
    published(root)?;
    let state: Value = serde_json::from_slice(&fs::read(root.join("pg-state.json"))?)?;
    let mut restart = startup(root)?;
    assert!(restart.prepare().await?.is_some());
    restart.shutdown().await;
    let after: Value = serde_json::from_slice(&fs::read(root.join("pg-state.json"))?)?;
    assert_eq!(
        state["migration_from_sqlite"],
        after["migration_from_sqlite"]
    );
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
    let prefix = package()?;
    recover(root, prefix.path(), "Complete the SQLite upgrade").await?;
    assert_eq!(before, hashes(root)?);
    let mut child = packaged_host(root, prefix.path()).spawn()?;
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
    let mut restarted = packaged_host(root, prefix.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    timeout(Duration::from_secs(120), async {
        loop {
            anyhow::ensure!(
                restarted.try_wait()?.is_none(),
                "server quit before cutover"
            );
            if root.join("pg-data/18/postmaster.pid").is_file()
                && root.join("pg-run/.s.PGSQL.5432").exists()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(restarted.id().context("server pid")?.to_string())
            .status()
            .await?
            .success()
    );
    timeout(Duration::from_secs(45), restarted.wait()).await??;
    published(root)?;
    recover(root, prefix.path(), "Complete the SQLite upgrade").await?;
    fs::rename(
        DataPaths::new(root).server_config(),
        root.join("saved.toml"),
    )?;
    recover(root, prefix.path(), "server configuration does not exist").await?;
    failure(root, "Restore the embedded PostgreSQL").await?;
    let missing = unbundled()?;
    assert!(
        output(packaged_host(root, missing.path()).spawn()?)
            .await?
            .contains("Restore the embedded PostgreSQL")
    );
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
        let prefix = package()?;
        let logs = output(packaged_host(&root, prefix.path()).spawn()?).await?;
        if long {
            assert!(
                logs.contains("upgrade_preflight")
                    && logs.contains("shorten --data-dir or use external PostgreSQL 18")
            );
            for name in ["pg-data", "pg-run", "stravia.db.v1.bak"] {
                assert!(!root.join(name).exists());
            }
        } else {
            assert!(logs.contains("repair source data"));
        }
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
    let prefix = package()?;
    assert!(
        output(packaged_host(root, prefix.path()).spawn()?)
            .await?
            .contains("Insufficient space")
    );
    assert_eq!(fs::metadata(paths.database())?.len(), size);
    assert_eq!(fs::read_dir(paths.database_dir())?.count(), 1);
    assert!(!root.join("stravia.db.v1.bak").exists());
    assert!(!root.join("pg-state.json").exists());
    Ok(())
}
