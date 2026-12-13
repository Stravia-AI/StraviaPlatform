//! Structured conflict/dependency blockers shared across Core, Worker, and transport layers.

use serde::{Deserialize, Serialize};

/// Structured dependency blocking deletion or destructive mutation of a resource
/// (returned under HTTP `409 Conflict` with `code: "resource_in_use"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBlocker {
    pub kind: String,
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ResourceBlocker {
    pub fn new(
        kind: impl Into<String>,
        id: impl Into<String>,
        label: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
            label: label.into(),
            detail,
        }
    }
}

/// Unified typed conflict error returned whenever a resource cannot be deleted
/// or mutated because active dependents still reference it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ResourceInUseError {
    pub message: String,
    pub blockers: Vec<ResourceBlocker>,
}

impl ResourceInUseError {
    pub const CODE: &'static str = "resource_in_use";

    pub fn new(message: impl Into<String>, blockers: Vec<ResourceBlocker>) -> Self {
        Self {
            message: message.into(),
            blockers,
        }
    }

    pub const fn code(&self) -> &'static str {
        Self::CODE
    }
}
