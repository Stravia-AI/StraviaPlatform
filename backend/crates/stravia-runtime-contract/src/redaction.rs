use crate::model_turn::ModelTurnError;
use crate::protocol::ir::{AiRequest, AiResponse};

pub use stravia_protocol_contract::redaction::{ProviderProof, RedactionError, RedactionTrace};

impl From<RedactionError> for ModelTurnError {
    fn from(error: RedactionError) -> Self {
        Self::new("reversible_redaction_failed", error.to_string())
    }
}

pub fn observe_provider_request(
    trace: &RedactionTrace,
    request: &AiRequest,
) -> Result<(), RedactionError> {
    if !trace.is_tracking() {
        trace.set_provider_proof(None);
        return Ok(());
    }
    let canonical = crate::protocol::ir::canonical::history_context_hash(&request.items);
    let controls = crate::protocol::ir::canonical::history_request_controls_hash(request);
    trace.set_provider_proof(Some(ProviderProof {
        context_hash: canonical,
        context_messages: request.items.len(),
        controls_fingerprint: crate::protocol::ir::canonical::hash_hex(&controls),
    }));
    Ok(())
}

pub fn observe_provider_response(
    trace: &RedactionTrace,
    response: &AiResponse,
) -> Result<(), RedactionError> {
    trace.update_provider_proof(|proof| {
        for item in &response.items {
            proof.context_hash = crate::protocol::ir::canonical::append_history_context_hash(
                &proof.context_hash,
                item,
            );
        }
        proof.context_messages += response.items.len();
    });
    Ok(())
}
