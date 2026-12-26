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
        for dir in [&run, &root.join("pg-data"), &data] {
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
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(run.join("supervisor.lock"))?;
        lock.try_lock()
            .context("PostgreSQL sidecar already supervised")?;
        Ok(Self {
            data,
            run,
            state: root.join("pg-state.json"),
            _lock: lock,
        })
    }

    pub fn load(&self, version: String) -> Result<State> {
        let mut state = match fs::read(&self.state) {
            Ok(bytes) => serde_json::from_slice::<State>(&bytes)?,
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
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}
