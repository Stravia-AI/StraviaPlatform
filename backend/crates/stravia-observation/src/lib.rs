//! Observation, flight recorder, history recall, content store, history markers, and performance telemetry.

pub mod billing;
pub mod content_store;
pub mod flight_recorder;
pub mod history_marker;
pub mod history_recall;
pub mod history_retention;
pub mod history_tail;
pub mod interaction_observation;
pub mod performance;
pub mod pg18;
pub mod recovery;
pub mod seam;
pub mod spend_reset;
pub mod startup_progress;
pub mod storage_codec;
#[cfg(feature = "test-support")]
pub mod storage_test_faults;
#[cfg(test)]
pub mod test_db {
    use std::sync::Arc;

    pub use stravia_observation_test_support::test_db::*;

    pub(crate) fn noop_generations() -> Arc<dyn crate::seam::AncestorHistorySource> {
        Arc::new(crate::seam::NoopAncestorHistorySource)
    }
}
pub mod types;
