use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy)]
pub enum RedactionError {
    Detection,
    Storage,
    /// An inactive reference cannot be safely sent upstream.
    InvalidText,
    MalformedEncodedText,
    UnredactableJsonKey,
    UnredactableAgentRoutingHeader,
    InvalidToolResultContentKind,
    SerializationFailed,
    AmbiguousToolResult,
}

impl fmt::Display for RedactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Detection => f.write_str("Reversible redaction detection failed"),
            Self::Storage => f.write_str("Reversible redaction storage failed"),
            Self::InvalidText => f.write_str("Reversible redaction text processing failed"),
            Self::MalformedEncodedText => f.write_str(
                "Correct malformed JSON escapes or encoded tool-result text before retrying",
            ),
            Self::UnredactableJsonKey => {
                f.write_str("Remove credentials from JSON object keys before retrying")
            }
            Self::UnredactableAgentRoutingHeader => f.write_str(
                "Remove credentials from agent message author and recipient fields before retrying",
            ),
            Self::InvalidToolResultContentKind => {
                f.write_str("Specify a valid tool-result content kind in the replayed history")
            }
            Self::SerializationFailed => f.write_str(
                "Cannot serialize protected content; check the JSON payload before retrying",
            ),
            Self::AmbiguousToolResult => f.write_str(
                "Cannot protect legacy tool-result history with unknown payload semantics",
            ),
        }
    }
}

impl std::error::Error for RedactionError {}

/// 只保留 Provider 视图的引用和语义证明，不保留映射秘密。
#[derive(Clone, Debug, Default)]
pub struct RedactionTrace(Arc<Mutex<TraceState>>);

#[derive(Debug, Default)]
struct TraceState {
    references: BTreeSet<String>,
    provider: Option<ProviderProof>,
    tracking: bool,
}

#[derive(Clone, Debug)]
pub struct ProviderProof {
    pub context_hash: [u8; 32],
    pub context_messages: usize,
    pub controls_fingerprint: String,
}

impl RedactionTrace {
    fn lock_state(&self) -> MutexGuard<'_, TraceState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_tracking(&self, tracking: bool) -> Result<(), RedactionError> {
        self.lock_state().tracking = tracking;
        Ok(())
    }

    pub fn is_tracking(&self) -> bool {
        self.lock_state().tracking
    }

    pub fn record(
        &self,
        references: impl IntoIterator<Item = String>,
    ) -> Result<(), RedactionError> {
        self.lock_state().references.extend(references);
        Ok(())
    }

    pub fn references(&self) -> Result<Vec<String>, RedactionError> {
        Ok(self.lock_state().references.iter().cloned().collect())
    }

    pub fn provider_proof(&self) -> Result<Option<ProviderProof>, RedactionError> {
        Ok(self.lock_state().provider.clone())
    }

    pub fn set_provider_proof(&self, proof: Option<ProviderProof>) {
        self.lock_state().provider = proof;
    }

    pub fn update_provider_proof(&self, update: impl FnOnce(&mut ProviderProof)) {
        if let Some(proof) = self.lock_state().provider.as_mut() {
            update(proof);
        }
    }
}
