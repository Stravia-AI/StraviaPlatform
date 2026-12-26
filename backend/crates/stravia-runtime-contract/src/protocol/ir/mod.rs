//! Internal Representation (IR) re-exported from `stravia-protocol-contract`,
//! augmented with host-only canonical hashing (`canonical`) and shared prefix views (`prefix`).

pub mod canonical;
pub mod prefix;
pub use prefix::{CanonicalPrefixView, PrefixDivergence};
pub use stravia_protocol_contract::protocol::ir::*;
