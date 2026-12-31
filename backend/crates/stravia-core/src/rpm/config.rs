use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const SETTINGS_KEY: &str = "rpm_admission";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RpmConfig {
    pub preferred_wait_ms: u64,
    pub total_wait_ms: u64,
    pub queue_capacity: usize,
    pub destinations: Vec<DestinationRpmLimit>,
}

impl Default for RpmConfig {
    fn default() -> Self {
        Self {
            preferred_wait_ms: 5_000,
            total_wait_ms: 30_000,
            queue_capacity: 128,
            destinations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DestinationRpmLimit {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_engine_id: Option<String>,
    pub model: String,
    pub rpm_limit: Option<i32>,
}

impl DestinationRpmLimit {
    pub(crate) fn destination_key(&self) -> super::runtime::DestinationKey {
        if let (Some(worker_id), Some(engine_id)) =
            (self.worker_id.as_deref(), self.worker_engine_id.as_deref())
        {
            super::runtime::DestinationKey::for_worker(worker_id, engine_id, &self.model)
        } else {
            super::runtime::DestinationKey::for_provider(&self.provider_id, &self.model)
        }
    }
}

impl RpmConfig {
    pub fn revision_key() -> String {
        format!("setting_revision:{SETTINGS_KEY}")
    }

    pub(crate) fn without_provider(raw: Option<&str>, id: &str) -> anyhow::Result<Option<String>> {
        let mut config = Self::from_setting(raw)?;
        let before = config.destinations.len();
        config
            .destinations
            .retain(|entry| entry.worker_id.is_some() || entry.provider_id != id);
        if before == config.destinations.len() {
            return Ok(None);
        }
        Ok(Some(serde_json::to_string(&config)?))
    }
    pub fn from_setting(value: Option<&str>) -> anyhow::Result<Self> {
        let config: Self = value
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.preferred_wait_ms <= self.total_wait_ms,
            "preferred_wait_ms must not exceed total_wait_ms"
        );
        anyhow::ensure!(
            self.total_wait_ms <= i64::MAX as u64,
            "total_wait_ms exceeds the supported duration"
        );
        anyhow::ensure!(self.queue_capacity > 0, "queue_capacity must be positive");
        let mut destinations = HashSet::new();
        for destination in &self.destinations {
            let has_worker =
                destination.worker_id.is_some() || destination.worker_engine_id.is_some();
            if has_worker {
                anyhow::ensure!(
                    destination.provider_id.is_empty(),
                    "destination cannot specify both provider_id and worker_id/worker_engine_id"
                );
                let worker_id = destination
                    .worker_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("worker_id must be nonempty and trimmed"))?;
                let engine_id = destination.worker_engine_id.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("worker_engine_id must be nonempty and trimmed")
                })?;
                anyhow::ensure!(
                    !worker_id.trim().is_empty() && worker_id.trim() == worker_id,
                    "worker_id must be nonempty and trimmed"
                );
                anyhow::ensure!(
                    !engine_id.trim().is_empty() && engine_id.trim() == engine_id,
                    "worker_engine_id must be nonempty and trimmed"
                );
            } else {
                anyhow::ensure!(
                    !destination.provider_id.trim().is_empty()
                        && destination.provider_id.trim() == destination.provider_id,
                    "provider_id must be nonempty and trimmed"
                );
            }
            anyhow::ensure!(
                !destination.model.trim().is_empty()
                    && destination.model.trim() == destination.model,
                "model must be nonempty and trimmed"
            );
            anyhow::ensure!(
                destination.rpm_limit.is_none_or(|limit| limit > 0),
                "rpm_limit must be positive or null"
            );
            anyhow::ensure!(
                destinations.insert(destination.destination_key()),
                "duplicate destination RPM configuration"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_shared_capacity_fields_are_rejected() {
        for setting in [
            r#"{"pools":[]}"#,
            r#"{"destinations":[{"provider_id":"p","model":"m","rpm_limit":1,"rpm_pool_id":null}]}"#,
        ] {
            assert!(RpmConfig::from_setting(Some(setting)).is_err());
        }
    }
}
