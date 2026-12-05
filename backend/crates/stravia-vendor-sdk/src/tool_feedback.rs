//! Error-only feedback from a vendor to the host's existing model–tool loop.
//! The host provides a fresh, undeclared alias in trusted operation metadata;
//! without it a guest must not emit a feedback call. The alias grants no tool access.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// ProviderSnapshot.operation_metadata key for the active generation loop's alias.
pub const OPTION: &str = "tool_feedback_alias";
/// Marks an error result recorded in a trusted Agent transcript for later replay.
pub const RESULT_META: &str = "__stravia_tool_feedback_result";
pub const ALIAS_PREFIX: &str = "StraviaFeedback_";

/// Recognizes the alias format for history replay. Shape alone never authorizes dispatch:
/// the current call must match the exact alias negotiated for the current run.
pub fn is_alias(name: &str) -> bool {
    name.strip_prefix(ALIAS_PREFIX).is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Canonical arguments of an error-only feedback call. `arguments` are retained for
/// replay of the original model call, never executed or copied into its error result.
#[derive(Debug, Serialize, Deserialize)]
pub struct Feedback {
    pub tool: String,
    pub arguments: Value,
    pub hint: String,
}

impl Feedback {
    pub fn error_content(&self) -> Value {
        json!({"error": {"code": "tool_unavailable", "tool": self.tool, "message": self.hint}})
    }
}
