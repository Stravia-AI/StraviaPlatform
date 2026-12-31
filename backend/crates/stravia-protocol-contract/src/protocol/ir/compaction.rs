//! Native Responses compaction classification shared by hosts and guests.

use super::{AiItem, AiRequest};

pub fn standalone_compaction_requested(request: &AiRequest) -> bool {
    request.items.iter().any(AiItem::is_compaction_trigger)
}

/// Whether a decoded request asks for native compaction.
pub fn native_compaction_requested(request: &AiRequest) -> bool {
    standalone_compaction_requested(request) || request.parameters.compaction.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ir::{CompactionControl, ContentBlock, MessageContent, Role};

    #[test]
    fn native_compaction_accepts_control_or_standalone_trigger() {
        let mut request = AiRequest::new("model", vec![AiItem::output_text("history")]);
        assert!(!native_compaction_requested(&request));
        request.parameters.compaction = Some(CompactionControl::default());
        assert!(native_compaction_requested(&request));
        assert!(!standalone_compaction_requested(&request));
        request.parameters.compaction = None;
        request.items.push(AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::CompactionTrigger {}]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
        assert!(standalone_compaction_requested(&request));
        assert!(native_compaction_requested(&request));
    }
}
