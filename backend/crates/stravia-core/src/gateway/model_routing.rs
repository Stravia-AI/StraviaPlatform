use super::Gateway;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelRoutingHoldKind {
    Temporary,
    Permanent,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ModelRoutingHoldInfo {
    pub kind: ModelRoutingHoldKind,
    pub reason: String,
    pub retry_at_unix_ms: Option<i64>,
}
pub type ModelRoutingHolds = HashMap<(String, String), ModelRoutingHoldInfo>;
pub trait ModelRoutingHoldProvider: Send + Sync {
    fn active_holds(&self) -> ModelRoutingHolds;
}
pub trait AllowanceSuspensionObserver: Send + Sync {
    fn on_changed(&self, provider_id: &str, model_id: Option<&str>);
}
impl Gateway {
    pub fn refresh_model_routing_holds(&self) {
        if let Some(source) = self.model_routing_hold_provider.get() {
            self.rpm_admission
                .policy
                .model_routing_holds
                .store(Arc::new(source.active_holds()));
            self.rpm_admission.targets_changed();
        }
    }
    pub fn model_routing_holds(&self) -> Arc<ModelRoutingHolds> {
        self.rpm_admission.policy.model_routing_holds.load_full()
    }
    pub fn notify_allowance_suspension_changed(&self, provider_id: &str, model_id: Option<&str>) {
        self.rpm_admission.targets_changed();
        if let Some(observer) = self.allowance_suspension_observer.get() {
            observer.on_changed(provider_id, model_id)
        }
    }
}
