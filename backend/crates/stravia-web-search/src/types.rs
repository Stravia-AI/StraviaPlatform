use std::time::Instant;

use serde::{Deserialize, Serialize};

use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::turn_chain::TurnNodeId;

pub type SearchTurnId = TurnNodeId;

#[derive(Debug, Clone)]
pub struct WebSearchInput {
    pub principal: Principal,
    pub query: String,
    pub previous_turn_id: Option<SearchTurnId>,
    pub policy: Option<WebSearchRunPolicy>,
    pub cancellation: CancellationToken,
    pub deadline: Instant,
}

// Historical Search Turn payloads may still carry a removed `blocked_domains`
// field; deserialization intentionally ignores unknown fields so persisted
// chains keep resolving. New public inputs reject the field at their own
// deny_unknown_fields boundary instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchRunPolicy {
    #[serde(default)]
    pub allowed_domains: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchCompletion {
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchReport {
    pub answer: String,
    pub sources: Vec<SearchSource>,
    #[serde(default)]
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchSource {
    pub path: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchResult {
    #[serde(
        rename = "path",
        with = "stravia_runtime_contract::turn_chain::serde_path"
    )]
    pub turn_id: SearchTurnId,
    pub completion: SearchCompletion,
    pub report: SearchReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchBackendKind {
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebSearchBackendDraft {
    External { route_id: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedWebSearchBackend {
    External { route_id: String },
}

impl ResolvedWebSearchBackend {
    pub fn kind(&self) -> WebSearchBackendKind {
        match self {
            Self::External { .. } => WebSearchBackendKind::External,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchConfig {
    pub revision: u64,
    pub enabled: bool,
    pub backend: Option<WebSearchBackendDraft>,
    pub updated_at: String,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq, Serialize, Deserialize)]
#[error("{message}")]
pub struct WebSearchError {
    pub backend: Option<WebSearchBackendKind>,
    pub code: String,
    pub message: String,
}

impl WebSearchError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            backend: None,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn backend(
        backend: WebSearchBackendKind,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            backend: Some(backend),
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchPhase {
    Started,
    Searching,
    Synthesizing,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WebSearchEvent {
    RunStarted {
        turn_id: SearchTurnId,
    },
    Progress {
        call_id: String,
        phase: WebSearchPhase,
        ordinal: u32,
    },
    Completed(WebSearchResult),
    Failed(WebSearchError),
}

impl WebSearchEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed(_) | Self::Failed(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_policy_payloads_ignore_the_removed_blocked_domains_field() {
        let policy: WebSearchRunPolicy = serde_json::from_value(serde_json::json!({
            "allowed_domains": ["example.com"],
            "blocked_domains": ["legacy.example"]
        }))
        .expect("historical Search Turn payloads must keep deserializing");

        assert_eq!(
            policy,
            WebSearchRunPolicy {
                allowed_domains: vec!["example.com".to_owned()]
            }
        );
    }
}
