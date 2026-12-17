use anyhow::Context;

use crate::db::models::{RouteConfig, RoutePurpose, TargetConfig, TargetConfigMode};

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct RouteRow {
    id: String,
    model_id: String,
    display_name: Option<String>,
    purpose: Option<RoutePurpose>,
    default_thinking_level: Option<String>,
    billing_json: Option<sqlx::types::Json<crate::pricing::BillingConfig>>,
    balance: String,
    is_enabled: bool,
    created_at: String,
}

impl RouteRow {
    pub(in crate::storage) fn into_route(self) -> RouteConfig {
        RouteConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            display_name: self.display_name,
            purpose: self.purpose,
            web_search_bound: false,
            default_thinking_level: self.default_thinking_level,
            billing: self.billing_json.map(|billing| billing.0),
            balance: self.balance,
            is_enabled: self.is_enabled,
            created_at: self.created_at,
            supported_thinking_levels: Vec::new(),
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets: Vec::new(),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct TargetRow {
    pub(in crate::storage) id: String,
    pub(in crate::storage) model_id: String,
    backend_kind: String,
    provider_id: Option<String>,
    worker_id: Option<String>,
    worker_engine_id: Option<String>,
    model: String,
    enabled: bool,
    priority: i32,
    first_token_timeout_ms: i64,
    target_retry_budget: i32,
    target_cooldown_ms: i64,
    config_mode: TargetConfigMode,
    created_at: String,
    thinking_level_map: sqlx::types::Json<Vec<crate::thinking::ThinkingLevelMapping>>,
    max_queue_wait_ms: Option<i64>,
}

impl TargetRow {
    pub(in crate::storage) fn destination(
        &self,
    ) -> anyhow::Result<crate::db::identity::TargetDestination> {
        match self.backend_kind.as_str() {
            "provider" => {
                let provider_id = self
                    .provider_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("provider target missing provider_id")?;
                Ok(crate::db::identity::TargetDestination::new(
                    provider_id.into(),
                    self.model.as_str().into(),
                ))
            }
            "worker" => {
                let worker_id = self
                    .worker_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_id")?;
                let engine_id = self
                    .worker_engine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .context("worker target missing worker_engine_id")?;
                Ok(crate::db::identity::TargetDestination::worker(
                    worker_id.into(),
                    engine_id.into(),
                    self.model.as_str().into(),
                ))
            }
            other => anyhow::bail!("unknown target backend_kind: {other}"),
        }
    }

    pub(in crate::storage) fn try_into_target(self) -> anyhow::Result<TargetConfig> {
        let destination = self.destination()?;
        let max_queue_wait_ms = self
            .max_queue_wait_ms
            .map(|value| u64::try_from(value).context("negative max_queue_wait_ms"))
            .transpose()?;
        Ok(TargetConfig {
            id: self.id.into(),
            model_id: self.model_id.into(),
            destination,
            enabled: self.enabled,
            priority: self.priority,
            first_token_timeout_ms: self.first_token_timeout_ms,
            target_retry_budget: self.target_retry_budget,
            target_cooldown_ms: self.target_cooldown_ms,
            max_queue_wait_ms,
            config_mode: self.config_mode,
            created_at: self.created_at,
            thinking_level_map: self.thinking_level_map.0,
            model_name: None,
            purpose_mismatch: false,
            route_purposes: Vec::new(),
        })
    }
}
