//! Pure canonical protocol DTOs, identifiers, thinking controls, and JSON helpers
//! shared by the Stravia host and Wasm vendor plugins.
//!
//! Host-only runtime contracts (`tokio`, `parking_lot`, `sha2`, hooks, deadlines,
//! cancellation, generation-chain hashing) intentionally live in `stravia-runtime-contract`
//! so Wasm plugins never pull host runtime dependencies.

pub mod json;
pub mod protocol;
pub mod redaction;
pub mod thinking;
