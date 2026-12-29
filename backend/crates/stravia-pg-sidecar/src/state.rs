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

const STATE_FILE: &str = "pg-state.json";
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

// 外接库没有本地集群参数。两种文档互斥，不能将外接完成标记当作可启动的本地库。
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Document {
    Embedded(Box<State>),
    External {
        migration_from_sqlite: ExternalMigration,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ExternalMigration {
    Backup(Migration),
    Remote {
        status: String,
        verified_remote: bool,
        verified_at: chrono::DateTime<chrono::Utc>,
    },
    // 旧卷可能只保留状态。只读，不用于新发布。
    Legacy {
        status: String,
    },
}

impl Document {
    fn read(path: &Path) -> Result<Option<Self>> {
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
        match input.read(true).open(path) {
            Ok(file) => Ok(Some(serde_json::from_reader(io::BufReader::new(file))?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn completed(&self) -> Result<bool> {
        let status = match self {
            Self::Embedded(state) => {
                state.validate()?;
                return Ok(state.completed_at()?.is_some());
            }
            Self::External {
                migration_from_sqlite,
            } => match migration_from_sqlite {
                ExternalMigration::Backup(m) => &m.status,
                ExternalMigration::Remote {
                    status,
                    verified_remote,
                    ..
                } => {
                    ensure!(*verified_remote, "unverified external migration");
                    status
                }
                ExternalMigration::Legacy { status } => status,
            },
        };
        Ok(status == "completed")
    }
}

pub fn migration_completed(root: &Path) -> Result<bool> {
    Document::read(&root.join(STATE_FILE))?
        .as_ref()
        .map_or(Ok(false), Document::completed)
}

/// 调用方已持有 PG 会话锁；同时持有与内嵌监督器相同的目录锁直到发布结束。
pub struct ExternalUpgrade {
    path: PathBuf,
    completed: bool,
    _lock: SupervisorLock,
}

impl ExternalUpgrade {
    pub fn begin(root: &Path) -> Result<Self> {
        let path = root.join(STATE_FILE);
        let lock = SupervisorLock::acquire(&root.join("pg-run"))?;
        let completed = match Document::read(&path)? {
            None => false,
            Some(Document::Embedded(_)) => anyhow::bail!("existing embedded PostgreSQL state"),
            Some(document) => {
                ensure!(
                    document.completed()?,
                    "incomplete external PostgreSQL state"
                );
                true
            }
        };
        Ok(Self {
            path,
            completed,
            _lock: lock,
        })
    }

    pub fn completed(&self) -> bool {
        self.completed
    }

    pub fn publish_verified_remote(self) -> Result<()> {
        self.publish(ExternalMigration::Remote {
            status: "completed".into(),
            verified_remote: true,
            verified_at: chrono::Utc::now(),
        })
    }

    pub fn publish_import(self, outcome: &UpgradeOutcome) -> Result<()> {
        ensure!(outcome.report.ok, "unverified migration");
        self.publish(ExternalMigration::Backup(Migration::from_outcome(
            "completed",
            outcome,
        )))
    }

    fn publish(self, migration_from_sqlite: ExternalMigration) -> Result<()> {
        ensure!(
            !self.completed && metadata(&self.path)?.is_none(),
            "existing PostgreSQL state"
        );
        atomic_write(
            &self.path,
            &serde_json::to_vec_pretty(&Document::External {
                migration_from_sqlite,
            })?,
        )
    }
}

impl Migration {
    fn from_outcome(status: &str, outcome: &UpgradeOutcome) -> Self {
        Self {
            status: status.into(),
            backup_file: outcome.backup_file.into(),
            backup_sha256: outcome.backup_sha256.clone(),
            verified_at: outcome.verified_at.to_rfc3339(),
        }
    }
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

fn prepare_directory(dir: &Path) -> Result<()> {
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
    Ok(())
}

impl SupervisorLock {
    fn acquire(run: &Path) -> Result<Self> {
        prepare_directory(run)?;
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
        Ok(lock)
    }
}

impl Layout {
    pub fn prepare(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let root = std::path::absolute(root)?;
        let run = root.join("pg-run");
        let data = root.join(RELATIVE_DATA);
        let lock = SupervisorLock::acquire(&run)?;
        prepare_directory(&root.join("pg-data"))?;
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
            state: root.join(STATE_FILE),
            migrating: false,
            _lock: lock,
        })
    }

    pub fn read_state(root: &Path) -> Result<State> {
        Self::read(&root.join(STATE_FILE))
    }

    fn read(path: &Path) -> Result<State> {
        let state = match Document::read(path)? {
            Some(Document::Embedded(state)) => *state,
            Some(Document::External { .. }) => {
                anyhow::bail!("external PostgreSQL migration requires a configured database")
            }
            None => State {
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
        };
        state.validate()?;
        Ok(state)
    }
}

impl State {
    fn validate(&self) -> Result<()> {
        let state = self;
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
        Ok(())
    }
}

impl Layout {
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

    pub fn publish_migration(
        &self,
        id: Uuid,
        outcome: &UpgradeOutcome,
        profile: super::RuntimeProfile,
    ) -> Result<()> {
        let path = self.migration_path(id);
        ensure!(
            metadata(&self.data)?.is_none()
                && path.symlink_metadata()?.is_dir()
                && metadata(&path.join("postmaster.pid"))?.is_none(),
            "invalid migration target"
        );
        // 停机 checkpoint 完成后、写 publishing 标记之前恢复正常配置；两种发布入口共用。
        atomic_write(
            &path.join("postgresql.auto.conf"),
            profile.tuning().as_bytes(),
        )?;
        let mut state = Self::read(&self.state)?;
        state.migration_from_sqlite = Some(Migration::from_outcome("publishing", outcome));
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
fn external_state_never_overwrites_embedded_or_unknown_state() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join(STATE_FILE);
    let layout = Layout::prepare(root.path())?;
    layout.save(&layout.load("18".into())?)?;
    drop(layout);
    let embedded = fs::read(&path)?;
    assert!(ExternalUpgrade::begin(root.path()).is_err());
    assert_eq!(fs::read(&path)?, embedded);
    for invalid in [
        r#"{"migration_from_sqlite":{"status":"completed","extra":true}}"#,
        r#"{"migration_from_sqlite":{"status":"completed"},"active_major":18}"#,
        r#"{"migration_from_sqlite":{"status":"completed","verified_remote":false,"verified_at":"2026-01-01T00:00:00Z"}}"#,
    ] {
        fs::write(&path, invalid)?;
        assert!(migration_completed(root.path()).is_err());
        assert!(ExternalUpgrade::begin(root.path()).is_err());
        assert_eq!(fs::read_to_string(&path)?, invalid);
    }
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
