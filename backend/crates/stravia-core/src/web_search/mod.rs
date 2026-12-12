use stravia_web_search::{ResolvedWebSearchBackend, WebSearchConfig, resolve_enabled_config};

pub(crate) mod direct;
pub(crate) mod host;

/// Check an effective project binding without starting a search. Disabled, missing
/// or incompatible routes are unavailable; route-store errors propagate.
pub(crate) async fn has_valid_binding(
    gateway: &crate::Gateway,
    config: &WebSearchConfig,
) -> anyhow::Result<bool> {
    Ok(bound_route(gateway, config).await?.is_some())
}

async fn bound_route(
    gateway: &crate::Gateway,
    config: &WebSearchConfig,
) -> anyhow::Result<Option<crate::db::models::RouteConfig>> {
    let Ok(ResolvedWebSearchBackend::External { route_id }) = resolve_enabled_config(config) else {
        return Ok(None);
    };
    let Some(route) = gateway.storage.routes().get(&route_id).await? else {
        return Ok(None);
    };
    let eligible = gateway
        .vendor_route_eligible(&route, stravia_vendor_sdk::Capability::Search)
        .await?;
    Ok(eligible.then_some(route))
}

#[cfg(test)]
mod tests;
