use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use stravia_v1_to_v2::orchestrator::UpgradeOutcome;
use tracing_subscriber::fmt::{
    format::Writer,
    time::{FormatTime, SystemTime},
};
use uuid::Uuid;

const RELATIVE_DATA: &str = "pg-data/18";
const AUTH_MODE: &str = "peer_uds_or_scram_loopback";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    schema_version: u32,
    active_major: u32,
    binary_version: String,
    data_dir_rel: String,
    locale_provider: String,
    builtin_locale: String,
    auth_mode: String,
    pub last_pid: u32,
    last_started_at: String,
    last_clean_shutdown_at: Option<String>,
    migration_from_sqlite: Option<Migration>,
    pending_major_upgrade: Option<serde_json::Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Migration {
    status: String,
    backup_file: String,
    backup_sha256: String,
    verified_at: String,
}

impl State {
    pub fn completed_at(&self) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        match &self.migration_from_sqlite {
            Some(m) if m.status == "completed" => Ok(Some(m.verified_at.parse()?)),
            _ => Ok(None),
        }
    }

    pub fn complete(&mut self) -> Result<()> {
        let migration = self
            .migration_from_sqlite
            .as_mut()
            .context("missing migration")?;
        ensure!(
            migration.status == "publishing",
            "unexpected migration status"
        );
        migration.status = "completed".into();
        Ok(())
    }
}

fn now() -> Result<String> {
    let mut timestamp = String::new();
    SystemTime.format_time(&mut Writer::new(&mut timestamp))?;
    Ok(timestamp)
}

pub(super) struct Layout {
    pub data: PathBuf,
    pub run: PathBuf,
    state: PathBuf,
    pub(super) migrating: bool,
    _lock: SupervisorLock,
}

// Unix 的 O_CLOEXEC 只在 exec 时生效。显式解锁，不让并发 fork 继承的
// 文件描述符在 Layout 销毁后继续占有 flock，阻碍发布时重新取得锁。
struct SupervisorLock(File);

impl Drop for SupervisorLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "could not unlock PostgreSQL supervisor lock");
        }
    }
}

impl Layout {
    pub fn prepare(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let root = std::path::absolute(root)?;
        let run = root.join("pg-run");
        let data = root.join(RELATIVE_DATA);
        for dir in [&run, &root.join("pg-data")] {
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(err) = builder.create(dir)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err.into());
            }
            ensure!(
                dir.symlink_metadata()?.is_dir(),
                "invalid sidecar directory"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock_path = run.join("supervisor.lock");
        ensure!(
            metadata(&lock_path)?.is_none_or(|meta| meta.is_file()),
            "invalid PostgreSQL lock file"
        );
        let lock = options
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)?;
        lock.try_lock()
            .context("PostgreSQL sidecar already supervised")?;
        let lock = SupervisorLock(lock);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            lock.0.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        if let Some(meta) = metadata(&data)? {
            ensure!(meta.is_dir(), "invalid sidecar directory");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
            }
        }
        // 仅清理持锁后可确认属于初始化流程的未发布目录，不删除 18 或跟随软链。
        for entry in fs::read_dir(root.join("pg-data"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(INIT_PREFIX))
                    .is_some_and(|suffix| Uuid::try_parse(suffix).is_ok())
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(Self {
            data,
            run,
            state: root.join("pg-state.json"),
            migrating: false,
            _lock: lock,
        })
    }

    pub fn read_state(root: &Path) -> Result<State> {
        Self::read(&root.join("pg-state.json"))
    }

    fn read(path: &Path) -> Result<State> {
        ensure!(
            metadata(path)?.is_none_or(|meta| meta.is_file()),
            "invalid PostgreSQL state file"
        );
        let mut input = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            input.custom_flags(libc::O_NOFOLLOW);
        }
        let state = match input.read(true).open(path) {
            Ok(file) => serde_json::from_reader::<_, State>(io::BufReader::new(file))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => State {
                schema_version: 1,
                active_major: 18,
                binary_version: String::new(),
                data_dir_rel: RELATIVE_DATA.into(),
                locale_provider: "builtin".into(),
                builtin_locale: "C.UTF-8".into(),
                auth_mode: AUTH_MODE.into(),
                last_pid: 0,
                last_started_at: String::new(),
                last_clean_shutdown_at: None,
                migration_from_sqlite: None,
                pending_major_upgrade: None,
            },
            Err(e) => return Err(e.into()),
        };
        // 不解析或拼接状态文件中的相对路径；升级由后续独立流程接管。
        ensure!(
            state.schema_version == 1
                && state.active_major == 18
                && state.data_dir_rel == RELATIVE_DATA
                && state.pending_major_upgrade.is_none(),
            "unsupported PostgreSQL data directory or state version"
        );
        ensure!(
            state.locale_provider == "builtin"
                && state.builtin_locale == "C.UTF-8"
                && state.auth_mode == AUTH_MODE,
            "unsupported PostgreSQL cluster configuration"
        );
        Ok(state)
    }

    pub fn load(&self, version: String) -> Result<State> {
        let mut state = Self::read(&self.state)?;
        if self.migrating {
            state.last_pid = 0;
        }
        state.binary_version = version;
        Ok(state)
    }

    pub fn save(&self, state: &State) -> Result<()> {
        if self.migrating {
            return Ok(());
        }
        atomic_write(&self.state, &serde_json::to_vec_pretty(state)?)
    }

    pub fn started(&self, state: &mut State, pid: u32) -> Result<()> {
        state.last_pid = pid;
        state.last_started_at = now()?;
        self.save(state)
    }

    pub fn stopped(&self, state: &mut State) -> Result<()> {
        state.last_clean_shutdown_at = Some(now()?);
        self.save(state)
    }

    pub fn migration_path(&self, id: Uuid) -> PathBuf {
        self.data.with_file_name(format!(".18.migrating.{id}"))
    }

    pub fn for_migration(mut self, id: Uuid) -> Self {
        self.data = self.migration_path(id);
        self.migrating = true;
        self
    }

    // 只回收本次发布留下且能与状态文件双向核对的集群，绝不覆盖未知的正式库。
    pub fn interrupted_publish(&self) -> Result<bool> {
        let state = Self::read(&self.state)?;
        let Some(m) = state
            .migration_from_sqlite
            .filter(|m| m.status == "publishing")
        else {
            return Ok(false);
        };
        let marker = self.data.join(".stravia-migration");
        Ok(metadata(&marker)?.is_some_and(|m| m.is_file())
            && fs::read_to_string(marker)? == m.backup_sha256)
    }

    pub fn publish_migration(&self, id: Uuid, outcome: &UpgradeOutcome) -> Result<()> {
        let path = self.migration_path(id);
        ensure!(
            metadata(&self.data)?.is_none()
                && path.symlink_metadata()?.is_dir()
                && metadata(&path.join("postmaster.pid"))?.is_none(),
            "invalid migration target"
        );
        let mut state = Self::read(&self.state)?;
        state.migration_from_sqlite = Some(Migration {
            status: "publishing".into(),
            backup_file: outcome.backup_file.into(),
            backup_sha256: outcome.backup_sha256.clone(),
            verified_at: outcome.verified_at.to_rfc3339(),
        });
        atomic_write(
            &path.join(".stravia-migration"),
            outcome.backup_sha256.as_bytes(),
        )?;
        self.save(&state)?;
        self.publish_dir(&path)
    }
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

const INIT_PREFIX: &str = ".18.init.";

impl Layout {
    pub fn staging(&self) -> Result<tempfile::TempDir> {
        let name = format!("{INIT_PREFIX}{}", Uuid::new_v4());
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        Ok(builder
            .prefix(&name)
            .rand_bytes(0)
            .tempdir_in(self.data.parent().context("missing pg-data")?)?)
    }

    pub fn publish(&self, staging: tempfile::TempDir) -> Result<()> {
        self.publish_dir(staging.path())?;
        drop(staging.keep());
        Ok(())
    }

    fn publish_dir(&self, staging: &Path) -> Result<()> {
        ensure!(
            fs::read_to_string(staging.join("PG_VERSION"))?.trim() == "18"
                && staging.join("global/pg_control").is_file(),
            "incomplete PostgreSQL initialization"
        );
        // initdb 默认同步文件和子目录；再同步目录本身及原子发布后的父目录。
        #[cfg(unix)]
        File::open(staging)?.sync_all()?;
        fs::rename(staging, &self.data)?;
        #[cfg(unix)]
        File::open(self.data.parent().context("missing pg-data")?)?.sync_all()?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[test]
fn supervisor_unlocks_even_with_an_inherited_file_description() -> Result<()> {
    let root = tempfile::tempdir()?;
    let layout = Layout::prepare(root.path())?;
    // dup 和 fork 一样引用同一 open file description，确定性模拟尚未 exec 的子进程。
    let inherited = layout._lock.0.try_clone()?;
    assert!(
        matches!(Layout::prepare(root.path()), Err(error) if error.to_string().contains("already supervised"))
    );
    drop(layout);
    let replacement = Layout::prepare(root.path())?;
    drop(inherited);
    drop(replacement);
    Ok(())
}

#[cfg(test)]
#[test]
fn failed_rename_removes_temporary_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("occupied");
    fs::create_dir(&target)?;
    let error = atomic_write(&target, b"state").expect_err("rename over directory");
    assert!(error.downcast_ref::<io::Error>().is_some());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing sidecar directory")?;
    let tmp = parent.join(format!(".tmp.{}", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create_new(true).write(true).open(&tmp)?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(error) = result {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            tracing::warn!(%cleanup, "could not remove temporary PostgreSQL file");
        }
        return Err(error.into());
    }
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}
