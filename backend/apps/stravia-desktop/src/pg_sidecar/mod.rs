pub use stravia_pg_sidecar::{PgEndpoint, PgSidecarSupervisor, ShutdownOutcome, SocketPathTooLong};
#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
pub(crate) mod update_guard;
#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
pub use update_guard::PgUpdatePause;
