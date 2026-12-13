mod config;
pub mod runtime;
pub use config::{DestinationRpmLimit, RpmConfig, SETTINGS_KEY};
pub use runtime::TargetAdmission;
pub(crate) use runtime::{
    AdmissionError, DestinationKey, RootRequest, SendAdmission, WorkerWaitSlotGuard,
    current_root_request, scope_root_request,
};
pub static CONFIG_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
