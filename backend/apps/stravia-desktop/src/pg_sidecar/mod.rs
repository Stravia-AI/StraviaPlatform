//! 桌面宿主在持有 InstanceLock 期间显式启动并注册此监督器；不改变默认存储。
mod config;
mod state;
mod supervisor;
mod update_guard;

pub use config::{PgEndpoint, SocketPathTooLong};
pub use supervisor::PgSidecarSupervisor;
pub use update_guard::PgUpdatePause;
