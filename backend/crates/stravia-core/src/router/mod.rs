pub(crate) mod cache_affinity;
pub(crate) mod continuation;
mod matcher;
pub(crate) mod selection;
pub mod selector;
pub(crate) mod vendor_rejection;

#[cfg(any(test, feature = "test-support"))]
pub use continuation::stamp_previous_response_id;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use continuation::stamp_previous_response_id;
pub(crate) use continuation::{
    ContinuationLookup, ContinuationTarget, GenerationParentTarget, clear_previous_response_id,
    parent_id_from_request,
};
pub use matcher::RouteCache;
pub(crate) use selection::RouteSelector;
pub use selection::worker_model_ready;
#[cfg(any(test, feature = "test-support"))]
pub use selector::target_key;
pub use selector::{
    AttemptFailureDisposition, ConversationIdentity, RouteAttemptContext, RouteAttemptPolicy,
    RouteAttemptReservation, RoutePolicyState, RouteSchedulingSnapshot, SelectedTarget,
    TargetRuntimeState, TargetRuntimeStatus, TargetSchedulingSnapshot, conversation_identity,
    persisted_target_key, selected_target_key,
};

use crate::db::models::RouteConfig;

impl RouteCache {
    pub fn match_model(&self, model: &str) -> Option<&RouteConfig> {
        matcher::match_model(&self.models, model)
    }

    /// A request's `model` names a logical Model ID, falling back to a Route ID.
    pub fn resolve(&self, model: &str) -> Option<&RouteConfig> {
        self.match_model(model)
            .or_else(|| self.models.iter().find(|route| route.id == model))
    }
}
