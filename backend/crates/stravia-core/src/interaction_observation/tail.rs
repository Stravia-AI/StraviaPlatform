pub(super) use crate::history_tail::{MAX_CANDIDATES, TailIndex, Window};

impl TailIndex {
    pub(super) fn associate_loaded(
        input: Option<&Window>,
        candidates: &[(String, String, &Window)],
    ) -> super::RunEvent {
        let matched = Self::associate_tail(input, candidates);
        super::RunEvent::RetainedTailAssociated {
            source_run_id: matched.source_run_id,
            source_interaction_id: matched.source_interaction_id,
            status: matched.status,
            candidate_count: matched.candidate_count,
            matched_units: matched.matched_units,
            matched_bytes: matched.matched_bytes,
            input_start: matched.input_start,
        }
    }
}
