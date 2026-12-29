//! 宿主共用 PostgreSQL 18 进程监督与版本化数据目录。
mod config;
#[cfg(unix)]
mod identity;
mod migration;
pub use migration::{StageError, StagedUpgrade, stage_upgrade};
mod process;
mod state;
mod supervisor;
#[cfg(all(test, windows))]
mod windows_tests;

pub use config::{Config, PgEndpoint, PgEndpointFingerprint, RuntimeProfile, SocketPathTooLong};
pub use state::{ExternalUpgrade, migration_completed};
pub use supervisor::{PgLifecycle, PgSidecarSupervisor, ShutdownOutcome};

pub fn runtime_present(bin: &std::path::Path) -> bool {
    ["postgres", "initdb", "pg_ctl"].iter().all(|name| {
        let Ok(meta) = bin
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
            .symlink_metadata()
        else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        meta.is_file()
    })
}
