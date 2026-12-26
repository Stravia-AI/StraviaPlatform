pub mod content;
pub mod payload;
mod sql;
pub mod syntax;

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub const PENDING_RETENTION: Duration = Duration::from_secs(60 * 60);

use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::ToolCall;

pub use sql::SqlHistoryMarkerStore;
pub use stravia_runtime_contract::thinking_provenance::{
    ThinkingProvenance, ThinkingSource, is_history_marker_token, protected_payload_digest,
};
#[cfg(any(test, feature = "test-support"))]
pub use syntax::render_text_projection_span;
pub use syntax::{
    HISTORY_MARKER_PREFIX, MarkerProjection, MarkerResolution, PROJECTION_DELIMITER_PREFIX,
    history_marker_references, render_history_marker, resolve_request_markers,
};
pub use syntax::{
    client_shaped_request, client_shaped_request_with_boundary, history_marker_commit_references,
    history_marker_references_in_text, history_marker_references_iter, mark_current_run_projected,
    new_reference, render_badge_thinking_end, render_badge_thinking_span,
    render_badge_thinking_start, render_history_marker_badge, render_history_marker_token,
    render_md_thinking_end, render_md_thinking_start, request_needs_marker_resolution,
    strip_markers_text, valid_reference,
};
#[cfg(test)]
pub use syntax::{render_history_marker_reference, render_preview_projection_span};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryMarkerKind {
    Platform,
    Thinking,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HiddenHistorySegment {
    Platform {
        call: ToolCall,
        result: ContentBlock,
    },
    Thinking {
        block: ContentBlock,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<ThinkingSource>,
    },
}

impl HiddenHistorySegment {
    pub fn kind(&self) -> HistoryMarkerKind {
        match self {
            Self::Platform { .. } => HistoryMarkerKind::Platform,
            Self::Thinking { .. } => HistoryMarkerKind::Thinking,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryMarker {
    pub reference: String,
    pub kind: HistoryMarkerKind,
    pub activity: String,
}

pub fn reserve_thinking_marker() -> HistoryMarker {
    HistoryMarker {
        reference: new_reference(),
        kind: HistoryMarkerKind::Thinking,
        activity: "Preserving protected reasoning".into(),
    }
}

#[derive(Debug, Clone)]
pub struct PlatformMarkerInput {
    pub tool_id: String,
    pub call: ToolCall,
    pub activity: String,
    pub execution_limit: Duration,
}

#[derive(Debug, Clone)]
pub struct PublicExecutionInput {
    pub source_run_id: Option<String>,
    pub retention: Duration,
    /// Original acceptance deadline, captured before any asynchronous work.
    pub deadline_unix_ms: i64,
}

#[derive(Debug, Clone)]
pub struct PublicExecution {
    pub id: String,
    pub marker_reference: String,
    pub state: PlatformExecutionState,
    pub deadline_unix_ms: i64,
    pub segment: Option<HiddenHistorySegment>,
}

#[derive(Debug, Clone)]
pub struct ThinkingMarkerInput {
    pub block: ContentBlock,
    pub source: Option<ThinkingSource>,
    pub activity: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformExecutionState {
    Pending,
    Running,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone)]
pub struct ResolvedHistoryMarker {
    pub marker: HistoryMarker,
    pub execution_state: Option<PlatformExecutionState>,
    pub execution_deadline_unix_ms: Option<i64>,
    pub segment: Option<HiddenHistorySegment>,
    pub published: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed,
    Busy,
    Terminal,
    NotFound,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryMarkerError {
    #[error("history marker storage failed: {0}")]
    Storage(String),
    #[error("history marker terminal payload conflicts with its immutable result")]
    TerminalConflict,
    #[error("history marker payload does not match its protected unit")]
    InvalidPayload,
}

#[async_trait]
pub trait HistoryMarkerStore: Send + Sync {
    async fn create_public_execution(
        &self,
        principal: &Principal,
        marker_reference: &str,
        input: PublicExecutionInput,
    ) -> Result<String, HistoryMarkerError>;

    async fn resolve_public_execution(
        &self,
        principal: &Principal,
        id: &str,
    ) -> Result<Option<PublicExecution>, HistoryMarkerError>;

    /// Calls `before_commit` exactly once after a successful transactional update,
    /// immediately before COMMIT. A false result explicitly rolls the update back
    /// and returns `TerminalConflict`. A COMMIT error can be ambiguous: a confirmed
    /// persisted handoff succeeds; otherwise the storage error remains unresolved.
    async fn handoff_public_execution(
        &self,
        principal: &Principal,
        id: &str,
        before_commit: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), HistoryMarkerError>;

    async fn recover_public_executions(&self) -> Result<(), HistoryMarkerError>;

    async fn create_platform(
        &self,
        principal: &Principal,
        input: PlatformMarkerInput,
    ) -> Result<HistoryMarker, HistoryMarkerError>;

    async fn create_thinking(
        &self,
        principal: &Principal,
        input: ThinkingMarkerInput,
    ) -> Result<HistoryMarker, HistoryMarkerError>;

    async fn create_reserved_thinking(
        &self,
        principal: &Principal,
        reserved: &HistoryMarker,
        input: ThinkingMarkerInput,
    ) -> Result<HistoryMarker, HistoryMarkerError>;

    async fn resolve(
        &self,
        principal: &Principal,
        reference: &str,
    ) -> Result<Option<ResolvedHistoryMarker>, HistoryMarkerError>;

    /// Resolve several markers in one pass; `resolved[i]` corresponds to
    /// `references[i]`. The default resolves serially; stores with real batch
    /// reads override it.
    async fn resolve_many(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<Vec<Option<ResolvedHistoryMarker>>, HistoryMarkerError> {
        let mut resolved = Vec::with_capacity(references.len());
        for reference in references {
            resolved.push(self.resolve(principal, reference).await?);
        }
        Ok(resolved)
    }

    async fn claim_execution(
        &self,
        principal: &Principal,
        reference: &str,
        owner_id: &str,
        lease: Duration,
    ) -> Result<ClaimOutcome, HistoryMarkerError>;

    async fn finish_execution(
        &self,
        principal: &Principal,
        reference: &str,
        owner_id: &str,
        state: PlatformExecutionState,
        segment: HiddenHistorySegment,
    ) -> Result<(), HistoryMarkerError>;

    async fn wait_terminal(
        &self,
        principal: &Principal,
        reference: &str,
    ) -> Result<Option<ResolvedHistoryMarker>, HistoryMarkerError>;

    /// 发布只记录首次发布时刻并清空未发布下限，不延长任何保留期。
    async fn publish(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<(), HistoryMarkerError>;

    /// 期限扫描入队后由回收步骤删除；`retention` 是当前统一天数。
    async fn sweep(&self, now: i64, retention: Duration) -> Result<u64, HistoryMarkerError>;
}

#[cfg(test)]
mod tests;
