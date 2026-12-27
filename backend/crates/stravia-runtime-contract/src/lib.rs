//! 跨能力 crate 共用的规范化语义与宿主执行契约。

pub mod agent;
pub mod artifact;
pub mod artifact_stream;
pub mod audit;
pub mod billing_hook;
mod cancellation;
pub mod db;
mod deadline;
pub mod domain_view;
pub mod hook;
pub mod identifier;
mod identity;
pub mod model_turn;
pub mod principal;
pub mod protocol;
pub mod provider_availability;
pub mod redaction;
pub mod replica_lease;
pub mod resource_blocker;
pub mod schema_extension;
mod settings;
pub mod thinking_provenance;
pub mod turn_chain;
pub mod usage;
pub mod wire_debug;

pub use billing_hook as billing_reservation;
pub use cancellation::CancellationToken;
pub use deadline::Deadline;
pub use identity::{DataPrincipal, Principal, continuation_key_for};
pub use resource_blocker::{ResourceBlocker, ResourceInUseError};
pub use settings::{SettingsResult, SettingsStore};
pub use stravia_protocol_contract::{json, thinking};
