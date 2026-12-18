//! 跨能力 crate 共用的规范化语义与宿主执行契约。

pub mod agent;
pub mod artifact;
mod cancellation;
mod deadline;
pub mod hook;
pub mod identifier;
mod identity;
pub mod model_turn;
pub mod protocol;
pub mod redaction;
pub mod resource_blocker;
pub mod turn_chain;
pub mod wire_debug;

pub use cancellation::CancellationToken;
pub use deadline::Deadline;
pub use identity::{DataPrincipal, Principal, continuation_key_for};
pub use resource_blocker::{ResourceBlocker, ResourceInUseError};
pub use stravia_protocol_contract::{json, thinking};
