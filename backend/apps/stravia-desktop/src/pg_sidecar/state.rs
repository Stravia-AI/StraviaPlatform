use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tracing_subscriber::fmt::{
    format::Writer,
    time::{FormatTime, SystemTime},
};
use uuid::Uuid;

const RELATIVE_DATA: &str = "pg-data/18";
const AUTH_MODE: &str = "peer_uds_or_scram_loopback";

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Migration {
    status: String,
    backup_file: String,
    backup_sha256: String,
    verified_at: String,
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
    _lock: File,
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            lock.set_permissions(fs::Permissions::from_mode(0o600))?;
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
            _lock: lock,
        })
    }

    pub fn load(&self, version: String) -> Result<State> {
        ensure!(
            metadata(&self.state)?.is_none_or(|meta| meta.is_file()),
            "invalid PostgreSQL state file"
        );
        let mut input = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            input.custom_flags(libc::O_NOFOLLOW);
        }
        let mut state = match input.read(true).open(&self.state) {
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
        state.binary_version = version;
        Ok(state)
    }

    pub fn started(&self, state: &mut State, pid: u32) -> Result<()> {
        state.last_pid = pid;
        state.last_started_at = now()?;
        atomic_write(&self.state, &serde_json::to_vec_pretty(state)?)
    }

    pub fn stopped(&self, state: &mut State) -> Result<()> {
        state.last_clean_shutdown_at = Some(now()?);
        atomic_write(&self.state, &serde_json::to_vec_pretty(state)?)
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
        ensure!(
            fs::read_to_string(staging.path().join("PG_VERSION"))?.trim() == "18"
                && staging.path().join("global/pg_control").is_file(),
            "incomplete PostgreSQL initialization"
        );
        // initdb 默认同步文件和子目录；再同步目录本身及原子发布后的父目录。
        #[cfg(unix)]
        File::open(staging.path())?.sync_all()?;
        fs::rename(staging.path(), &self.data)?;
        drop(staging.keep());
        #[cfg(unix)]
        File::open(self.data.parent().context("missing pg-data")?)?.sync_all()?;
        Ok(())
    }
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
