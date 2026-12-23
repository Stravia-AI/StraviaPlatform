use super::{
    PlatformLlmConfig, PlatformLlmConfigView, PlatformLlmError, PlatformLlmRouteSummary,
    PlatformLlmStatus, SETTINGS_KEY, UpdatePlatformLlmConfig,
};
use crate::Gateway;
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::storage::VersionedSetting;

fn normalize_route_id(route_id: Option<String>) -> Option<String> {
    route_id.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

pub(crate) fn is_eligible_route(route: &RouteConfig) -> bool {
    route.is_enabled
        && route.purpose == Some(RoutePurpose::Inference)
        && route.targets.iter().any(|target| target.enabled)
}

fn route_summary(route: &RouteConfig) -> PlatformLlmRouteSummary {
    PlatformLlmRouteSummary {
        id: route.id.clone().into(),
        model_id: route.model_id.clone().into(),
        display_name: route.effective_display_name().to_string(),
    }
}

pub async fn load(gateway: &Gateway) -> Result<PlatformLlmConfig, PlatformLlmError> {
    Ok(decode(
        gateway
            .storage
            .settings()
            .get(SETTINGS_KEY)
            .await?
            .as_deref(),
    )?
    .value)
}
fn decode(raw: Option<&str>) -> Result<VersionedSetting<PlatformLlmConfig>, PlatformLlmError> {
    let mut saved: VersionedSetting<PlatformLlmConfig> =
        VersionedSetting::read(raw).map_err(|_| {
            PlatformLlmError::new(
                "platform_llm_config_invalid",
                "Invalid platform LLM configuration",
            )
        })?;
    saved.value.route_id = normalize_route_id(saved.value.route_id);
    Ok(saved)
}
pub async fn admin_view(gateway: &Gateway) -> Result<PlatformLlmConfigView, PlatformLlmError> {
    let current = decode(
        gateway
            .storage
            .settings()
            .get(SETTINGS_KEY)
            .await?
            .as_deref(),
    )?;
    view(gateway, current.value, current.revision).await
}

pub async fn eligible_routes(
    gateway: &Gateway,
) -> Result<Vec<PlatformLlmRouteSummary>, PlatformLlmError> {
    let mut routes: Vec<PlatformLlmRouteSummary> = gateway
        .storage
        .routes()
        .list()
        .await?
        .into_iter()
        .filter(is_eligible_route)
        .map(|route| route_summary(&route))
        .collect();
    routes.sort_by(|left, right| {
        left.display_name
            .to_lowercase()
            .cmp(&right.display_name.to_lowercase())
            .then_with(|| left.model_id.cmp(&right.model_id))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(routes)
}

async fn view(
    gateway: &Gateway,
    config: PlatformLlmConfig,
    revision: u64,
) -> Result<PlatformLlmConfigView, PlatformLlmError> {
    let eligible = eligible_routes(gateway).await?;
    let route_id = normalize_route_id(config.route_id);
    let Some(bound_id) = route_id else {
        return Ok(PlatformLlmConfigView {
            revision,
            route_id: None,
            status: PlatformLlmStatus::Unset,
            route: None,
            eligible_routes: eligible,
        });
    };
    if let Some(found) = eligible.iter().find(|candidate| candidate.id == bound_id) {
        return Ok(PlatformLlmConfigView {
            revision,
            route_id: Some(bound_id),
            status: PlatformLlmStatus::Available,
            route: Some(found.clone()),
            eligible_routes: eligible,
        });
    }
    Ok(PlatformLlmConfigView {
        revision,
        route_id: Some(bound_id),
        status: PlatformLlmStatus::Unavailable,
        route: None,
        eligible_routes: eligible,
    })
}

pub async fn save(
    gateway: &Gateway,
    update: UpdatePlatformLlmConfig,
) -> Result<PlatformLlmConfigView, PlatformLlmError> {
    let current = decode(
        gateway
            .storage
            .settings()
            .get(SETTINGS_KEY)
            .await?
            .as_deref(),
    )?;
    compare_and_save(gateway, update, current.revision).await
}
pub async fn compare_and_save(
    gateway: &Gateway,
    update: UpdatePlatformLlmConfig,
    revision: u64,
) -> Result<PlatformLlmConfigView, PlatformLlmError> {
    let settings = gateway.storage.settings();
    let expected = settings.get(SETTINGS_KEY).await?;
    if decode(expected.as_deref())?.revision != revision {
        return Err(PlatformLlmError::new(
            "CONFIG_CONFLICT",
            "Configuration changed. Reload before saving.",
        ));
    }
    let revision = revision
        .checked_add(1)
        .ok_or_else(|| PlatformLlmError::new("platform_llm_config_invalid", "Invalid revision"))?;
    let route_id = normalize_route_id(update.route_id);
    if let Some(id) = route_id.as_deref() {
        let eligible = eligible_routes(gateway).await?;
        if !eligible.iter().any(|candidate| candidate.id == id) {
            return Err(PlatformLlmError::new(
                "platform_llm_route_invalid",
                "Select an enabled inference Route with at least one enabled Target",
            ));
        }
    }
    let config = PlatformLlmConfig { route_id };
    let serialized = serde_json::to_string(&VersionedSetting {
        revision,
        value: &config,
    })
    .map_err(anyhow::Error::from)?;
    let result = view(gateway, config, revision).await?;
    if !settings
        .compare_and_set(SETTINGS_KEY, expected.as_deref(), &serialized, None)
        .await?
    {
        return Err(PlatformLlmError::new(
            "CONFIG_CONFLICT",
            "Configuration changed. Reload before saving.",
        ));
    }
    crate::storage::bump_config_epoch(settings)
        .await
        .map_err(|_| {
            PlatformLlmError::new(
                "OPERATION_COMMITTED",
                "Reload platform model configuration.",
            )
        })?;
    Ok(result)
}

pub async fn resolve_active_route(gateway: &Gateway) -> Result<RouteConfig, PlatformLlmError> {
    let config = load(gateway).await?;
    let Some(route_id) = config.route_id else {
        return Err(PlatformLlmError::new(
            "platform_llm_not_configured",
            "No platform task model is configured",
        ));
    };
    let route = {
        let cache = gateway.model_cache.read().await;
        cache
            .models
            .iter()
            .find(|route| route.id.as_str() == route_id.as_str())
            .cloned()
    };
    let Some(route) = route else {
        return Err(PlatformLlmError::new(
            "platform_llm_route_unavailable",
            "Configured platform task model is unavailable",
        ));
    };
    if !is_eligible_route(&route) {
        return Err(PlatformLlmError::new(
            "platform_llm_route_unavailable",
            "Configured platform task model is unavailable",
        ));
    }
    Ok(route)
}
