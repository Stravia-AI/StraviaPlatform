//! 宿主共用 PostgreSQL 18 进程监督与版本化数据目录。
mod config;
#[cfg(unix)]
mod identity;
mod migration;
pub use migration::{StageError, StagedUpgrade, stage_upgrade};
mod process;
mod process_tree;
mod state;
mod supervisor;
#[cfg(all(test, windows))]
mod windows_tests;

pub use config::{Config, PgEndpoint, PgEndpointFingerprint, SocketPathTooLong};
pub use process_tree::ManagedProcessTree;
pub use supervisor::{PgLifecycle, PgSidecarSupervisor, ShutdownOutcome};

pub fn runtime_present(bin: &std::path::Path) -> bool {
    ["postgres", "initdb", "pg_ctl"].iter().all(|name| {
        bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
            .is_file()
    })
}
