//! 桌面宿主在持有 InstanceLock 期间显式启动并注册此监督器；不改变默认存储。
mod config;
#[cfg(unix)]
mod identity;
mod process;
mod state;
mod supervisor;
mod update_guard;
#[cfg(all(test, windows))]
mod windows_tests;

pub use config::{PgEndpoint, SocketPathTooLong};
pub use supervisor::{PgSidecarSupervisor, ShutdownOutcome};
pub use update_guard::PgUpdatePause;
