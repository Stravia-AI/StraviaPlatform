use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};

#[cfg(test)]
use crate::extensions::CeCapabilityProvider;
use crate::extensions::{CapabilitiesResponse, CapabilityProvider};
use crate::http_auth::{AdminHttpState, auth_router, require_admin};
use serde::Deserialize;
use stravia_admin::{
    BindRouteInput, ProviderConnectionCheckInput, TargetGroupThinkingRegenerateInput,
    TargetGroupThinkingResetInput, UnbindRouteInput,
};
use stravia_core::Gateway;
use stravia_core::auth::{
    AuthCompletionInput, AuthSessionCandidate, AuthSessionStatusData, OAuthCallbackMode,
};
use stravia_core::provider_catalog::CatalogError;
use stravia_core::provider_models::{
    CreateManualProviderModel, ModelChangeQuery, ProviderModelSelectionPolicy,
    ProviderModelSyncFailure, RestoreProviderModelSync, UpdateProviderModel,
    UpdateProviderModelSelection, UpdateProviderModelSyncState,
};
use stravia_media::admin::MediaUnderstandingConfigUpdate;
use stravia_web_search::WebSearchConfig;

use crate::oauth_callback::OAuthCallbackManager;
use stravia_core::db::models::*;

/// 为 Desktop 装配与 Server 相同的 CLI 令牌和身份接口，不挂载 Web 批准入口。
/// 挂在 `/api/v1` 下；仅从直连 Host 恢复实例地址，不信任转发头。
pub fn desktop_cli_router(auth: stravia_admin::identity::cli::CliAuth) -> Router {
    crate::AdminEntryPolicy::default().protect(cli::client_router(auth))
}

mod account_preferences;
mod cli;
mod cli_admin;
mod cli_tools;
mod connect_clients;
mod money;
mod performance;
mod platform_llm;
mod provider_allowances;
use connect_clients::preview_connect_client_handler;
use provider_allowances::{
    get_provider_allowance, list_provider_allowances, refresh_provider_allowance,
    replace_provider_allowance_guards, reset_provider_allowance,
};

#[cfg(test)]
pub(crate) fn create_unprotected_router(gateway: Gateway) -> Router {
    create_router_inner(
        gateway,
        None,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    )
}

pub(crate) fn operations() -> crate::operations::OperationRegistry {
    projects::operations()
}

pub(crate) fn create_router(
    gateway: Gateway,
    auth: AdminHttpState,
    capability_provider: Arc<dyn CapabilityProvider>,
    registry: Option<crate::operations::RegisteredOperations>,
    extra_admin_routes: Option<Router<Gateway>>,
    extra_public_routes: Option<Router>,
) -> Router {
    create_router_inner(
        gateway,
        Some(auth),
        capability_provider,
        registry,
        extra_admin_routes,
        extra_public_routes,
    )
}

async fn instance_window(
    State(gateway): State<Gateway>,
    Extension(principal): Extension<stravia_admin::identity::AdminPrincipal>,
) -> axum::response::Response {
    if !principal.is_instance_admin() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = match gateway.instance_window_status().await {
        Ok(status) => Json(status).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"code":error.code()})),
        )
            .into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

// Axum 不公开路由表。让预检与宿主装配使用同一组声明，避免另维护路径白名单。
#[derive(Default)]
struct FixedRoutes {
    router: Router<Gateway>,
    paths: Vec<&'static str>,
}

impl FixedRoutes {
    fn route(mut self, path: &'static str, methods: axum::routing::MethodRouter<Gateway>) -> Self {
        self.paths.push(path);
        self.router = self.router.route(path, methods);
        self
    }

    fn merge(mut self, other: Self) -> Self {
        self.paths.extend(other.paths);
        self.router = self.router.merge(other.router);
        self
    }
}

const CAPABILITIES: &str = "/capabilities";

pub(crate) fn fixed_paths() -> impl Iterator<Item = &'static str> {
    fixed_admin()
        .paths
        .into_iter()
        .chain(fixed_public().paths)
        .chain([CAPABILITIES])
}

fn fixed_admin() -> FixedRoutes {
    let providers_item = get(get_provider_handler)
        .put(update_provider_handler)
        .delete(delete_provider_handler);
    let web_providers_item = get(get_web_provider_handler)
        .put(update_web_provider_handler)
        .delete(delete_web_provider_handler);

    let models_item = get(get_model_handler)
        .put(update_model_handler)
        .delete(delete_model_handler);
    let api_keys_item = get(get_api_key_handler)
        .put(update_api_key_handler)
        .delete(delete_api_key_handler);

    FixedRoutes::default()
        .route("/system/extensions", get(list_loaded_extensions))
        .merge(vendor_plugins::routes())
        .route(
            "/connect-clients/preview",
            post(preview_connect_client_handler),
        )
        .route(
            "/connect-clients/prompts",
            post(connect_clients::issue_prompt),
        )
        .route(
            "/connect-clients/omp-options",
            post(connect_clients::omp_options_handler),
        )
        .route("/vendors", get(list_vendor_metadata))
        .route(
            "/media-generation/config",
            get(get_media_generation_config).put(update_media_generation_config),
        )
        .route(
            "/media-generation/eligible-routes",
            get(eligible_media_generation_routes),
        )
        .route("/media-understanding", get(get_media_understanding_handler))
        .route(
            "/media-understanding/{kind}",
            put(update_media_understanding_handler),
        )
        .route(
            "/platform-llm",
            get(platform_llm::get_platform_llm_config)
                .put(platform_llm::update_platform_llm_config),
        )
        .route(
            "/platform-llm/conversation-title",
            post(platform_llm::generate_conversation_title),
        )
        .route(
            "/platform-llm/provider-config-group",
            post(platform_llm::generate_provider_config_group),
        )
        .route("/catalog/providers", get(catalog_providers_handler))
        .route("/catalog/models", get(canonical_models_handler))
        .route(
            "/catalog/providers/{provider_id}/channels/{channel_id}/models",
            get(catalog_models_handler),
        )
        .route("/catalog/refresh", post(catalog_refresh_handler))
        // Tombstone the removed endpoint before `/providers/{id}` can capture
        // `presets` as a provider ID.
        .route(
            "/providers/presets",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        // Capability drift persistence was removed. Keep this former list path
        // from being interpreted as a provider ID while older UIs phase out.
        .route(
            "/providers/image-capability-drifts",
            get(|| async { Json(serde_json::json!({ "data": [] })) }),
        )
        .route(
            "/workers",
            get(workers::list_workers_handler).post(workers::create_worker_handler),
        )
        .route("/workers/events", get(workers::worker_events_handler))
        .route(
            "/workers/download-settings",
            get(workers::get_worker_download_settings_handler)
                .put(workers::update_worker_download_settings_handler),
        )
        .route(
            "/workers/hub-credentials",
            get(workers::get_worker_hub_credentials_handler)
                .put(workers::put_worker_hub_credential_handler),
        )
        .route(
            "/workers/hub-credentials/{hub}",
            delete(workers::delete_worker_hub_credential_handler),
        )
        .route(
            "/workers/{id}",
            get(workers::get_worker_handler)
                .put(workers::update_worker_handler)
                .delete(workers::delete_worker_handler),
        )
        .route("/workers/{id}/drain", post(workers::drain_worker_handler))
        .route(
            "/workers/{id}/activate",
            post(workers::activate_worker_handler),
        )
        .route(
            "/workers/{id}/disable",
            post(workers::disable_worker_handler),
        )
        .route("/workers/{id}/revoke", post(workers::revoke_worker_handler))
        .route(
            "/workers/{id}/enrollment-tokens",
            get(workers::list_enrollment_tokens_handler)
                .post(workers::issue_enrollment_token_handler),
        )
        .route(
            "/workers/{id}/enrollment-tokens/{token_id}",
            delete(workers::revoke_enrollment_token_handler),
        )
        .route(
            "/workers/{id}/credentials/rotate",
            post(workers::rotate_worker_credentials_handler),
        )
        .route(
            "/workers/{id}/components",
            get(workers::list_worker_components_handler),
        )
        .route(
            "/workers/{id}/components/{component_id}",
            delete(workers::uninstall_worker_component_handler),
        )
        .route(
            "/workers/{id}/components/{component_id}/preflight",
            post(workers::preflight_worker_component_handler),
        )
        .route(
            "/workers/{id}/components/{component_id}/install",
            post(workers::install_worker_component_handler),
        )
        .route(
            "/workers/{id}/models",
            get(workers::list_worker_models_handler),
        )
        .route(
            "/workers/{id}/models/discover",
            get(workers::discover_worker_models_handler),
        )
        .route(
            "/workers/{id}/models/hub-resolve",
            post(workers::hub_resolve_worker_models_handler),
        )
        .route(
            "/workers/{id}/models/card",
            post(workers::fetch_worker_model_card_handler),
        )
        .route(
            "/workers/{id}/models/license-acceptances",
            post(workers::record_worker_model_license_acceptance_handler),
        )
        .route(
            "/workers/{id}/models/probe-local",
            post(workers::probe_local_worker_models_handler),
        )
        .route(
            "/workers/{id}/models/import-local",
            post(workers::import_local_worker_models_handler),
        )
        .route(
            "/workers/{id}/models/{engine_id}/{model_id}",
            put(workers::update_worker_model_handler).delete(workers::delete_worker_model_handler),
        )
        .route(
            "/workers/{id}/models/{engine_id}/{model_id}/check-update",
            post(workers::check_worker_model_update_handler),
        )
        .route(
            "/workers/{id}/model-downloads",
            get(workers::list_worker_model_downloads_handler)
                .post(workers::enqueue_worker_model_download_handler),
        )
        .route(
            "/workers/{id}/model-downloads/{job_id}/pause",
            post(workers::pause_worker_model_download_handler),
        )
        .route(
            "/workers/{id}/model-downloads/{job_id}/resume",
            post(workers::resume_worker_model_download_handler),
        )
        .route(
            "/workers/{id}/model-downloads/{job_id}/retry",
            post(workers::retry_worker_model_download_handler),
        )
        .route(
            "/workers/{id}/model-downloads/{job_id}/cancel",
            post(workers::cancel_worker_model_download_handler),
        )
        .route(
            "/workers/{id}/storage/gc",
            post(workers::gc_worker_storage_handler),
        )
        .route(
            "/workers/{id}/tasks",
            get(workers::list_worker_tasks_handler),
        )
        .route(
            "/workers/{id}/telemetry/history",
            get(workers::get_worker_telemetry_history_handler),
        )
        .route(
            "/providers",
            get(list_providers).post(create_provider_handler),
        )
        .route(
            "/providers/configuration-preview",
            post(preview_provider_configuration_handler),
        )
        .route(
            "/providers/{id}/connect-copy",
            post(connect_provider_copy_handler),
        )
        .route(
            "/providers/{id}/copies/{request_id}",
            get(provider_copy_status_handler),
        )
        .route(
            "/providers/publish-bindings",
            post(publish_provider_bindings_handler),
        )
        .route(
            "/providers/{id}/cost-plans",
            get(money::list_cost_plans).post(money::append_cost_plan),
        )
        .route("/providers/{id}", providers_item)
        .route("/providers/{id}/test", post(test_provider_handler))
        .route(
            "/providers/{id}/model-allowance-suspension",
            delete(clear_provider_model_allowance_suspensions_handler),
        )
        .route(
            "/providers/{id}/account-hold/links",
            post(provider_account_hold_links_handler),
        )
        .route(
            "/providers/{id}/account-hold/resume",
            post(resume_provider_account_hold_handler),
        )
        .route(
            "/currency",
            get(money::get_currency).put(money::put_currency),
        )
        .route("/user-quota/rpm", get(get_user_rpm).put(put_user_rpm))
        .route("/web-provider-kinds", get(list_web_provider_kinds_handler))
        .route(
            "/web-providers",
            get(list_web_providers_handler).post(create_web_provider_handler),
        )
        .route("/web-providers/{id}", web_providers_item)
        .route("/web-providers/{id}/test", post(test_web_provider_handler))
        .route(
            "/web-access/settings",
            get(get_web_access_settings_handler).put(update_web_access_settings_handler),
        )
        .route(
            "/web-search/config",
            get(get_web_search_config_handler).put(update_web_search_config_handler),
        )
        .route(
            "/web-search/external-routes",
            get(list_external_search_routes_handler),
        )
        .route(
            "/providers/{id}/test-models",
            get(test_provider_models_handler),
        )
        .route(
            "/providers/{id}/models",
            get(provider_models_handler).post(create_provider_model_handler),
        )
        .route(
            "/providers/{id}/models/sync",
            post(sync_provider_models_handler),
        )
        .route(
            "/providers/{id}/models/sync-state",
            get(provider_model_sync_state_handler).put(update_provider_model_sync_state_handler),
        )
        .route("/model-changes", get(list_model_changes_handler))
        .route("/model-changes/{id}", get(get_model_change_handler))
        .route(
            "/providers/{id}/model",
            get(get_provider_model_handler)
                .put(update_provider_model_handler)
                .delete(delete_provider_model_handler),
        )
        .route(
            "/providers/{id}/model/prepare",
            post(prepare_provider_model_handler),
        )
        .route(
            "/providers/{id}/model/selection",
            put(update_provider_model_selection_handler),
        )
        .route(
            "/providers/{id}/model/restore-sync",
            post(restore_provider_model_sync_handler),
        )
        .route(
            "/providers/{id}/model-capabilities",
            get(provider_model_capabilities_handler),
        )
        .route(
            "/providers/{id}/oauth/status",
            get(get_provider_oauth_status_handler),
        )
        .route(
            "/providers/{id}/oauth/reconnect",
            post(reconnect_provider_oauth_handler),
        )
        .route(
            "/providers/{id}/oauth/logout",
            post(logout_provider_oauth_handler),
        )
        .route(
            "/providers/{id}/oauth/bind",
            post(bind_provider_oauth_handler),
        )
        .route("/providers/oauth", post(create_oauth_provider_handler))
        .route("/oauth/sessions/init", post(init_oauth_session_handler))
        .route(
            "/oauth/sessions/refresh-token",
            post(refresh_token_oauth_session_handler),
        )
        .route(
            "/oauth/sessions/{id}/status",
            get(get_oauth_session_status_handler),
        )
        .route(
            "/oauth/sessions/{id}/cancel",
            post(cancel_oauth_session_handler),
        )
        .route(
            "/oauth/sessions/{id}/complete",
            post(complete_oauth_session_handler),
        )
        .route(
            "/oauth/sessions/{id}/proxy",
            put(update_oauth_session_proxy_handler),
        )
        .route(
            "/models",
            get(list_models_handler).post(create_model_handler),
        )
        .route("/models/bind", post(bind_route_handler))
        .route("/models/bind-batch", post(bind_routes_handler))
        .route("/models/unbind", post(unbind_route_handler))
        .route(
            "/models/{route_id}/target-statuses",
            get(get_model_target_statuses_handler),
        )
        .route(
            "/models/{route_id}/targets/{target_id}/thinking-map/reset",
            post(reset_target_thinking_mapping_handler),
        )
        .route(
            "/models/{route_id}/targets/{target_id}/thinking-map/regenerate",
            post(regenerate_target_thinking_map_handler),
        )
        .route(
            "/models/{route_id}/target-groups/thinking-map/reset",
            post(reset_target_group_thinking_mapping_handler),
        )
        .route(
            "/models/{route_id}/target-groups/thinking-map/regenerate",
            post(regenerate_target_group_thinking_map_handler),
        )
        .route("/models/{route_id}", models_item.clone())
        // Deprecated: use /models instead
        .route(
            "/routes",
            get(list_models_handler).post(create_model_handler),
        )
        .route("/routes/{route_id}", models_item)
        .route("/spend/preview", post(money::preview_spend_reset))
        .route(
            "/user-quota/spend",
            get(money::get_user_spend).put(money::put_user_spend),
        )
        .route("/user-quota/spend/reset", post(money::reset_user_spend))
        .route("/projects/{project_id}/models", get(project_models_handler))
        .route(
            "/projects/{project_id}/effective-config",
            get(get_project_effective_config_handler),
        )
        .route(
            "/projects/{project_id}/features/web-search",
            put(update_project_web_search_override_handler),
        )
        .route(
            "/projects/{project_id}/features/web-fetch",
            put(update_project_web_fetch_override_handler),
        )
        .route(
            "/projects/{project_id}/features/media-understanding/image",
            put(update_project_media_understanding_image_override_handler),
        )
        .route(
            "/projects/{project_id}/features/media-understanding/audio",
            put(update_project_media_understanding_audio_override_handler),
        )
        .route(
            "/projects/{project_id}/features/media-generation/image",
            put(update_project_media_generation_image_override_handler),
        )
        .route(
            "/projects/{project_id}/features/media-generation/speech",
            put(update_project_media_generation_speech_override_handler),
        )
        .route(
            "/projects/{project_id}/features/reversible-redaction",
            put(update_project_reversible_redaction_override_handler),
        )
        .route(
            "/projects/{project_id}/redaction/custom-rules",
            get(list_project_custom_credential_rules_handler)
                .post(create_project_custom_credential_rule_handler),
        )
        .route(
            "/projects/{project_id}/redaction/custom-rules/{rule_id}",
            put(update_project_custom_credential_rule_handler)
                .delete(delete_project_custom_credential_rule_handler),
        )
        .route(
            "/projects/{project_id}/redaction/test",
            post(test_project_credentials_handler),
        )
        .route(
            "/api-keys",
            get(list_api_keys_handler).post(create_api_key_handler),
        )
        .route(
            "/api-keys/{id}/spend/reset",
            post(reset_api_key_spend_handler),
        )
        .route("/api-keys/{id}", api_keys_item)
        .route("/reversible-redaction/rules", get(credential_rules))
        .route(
            "/reversible-redaction/disabled-rules",
            put(set_disabled_credential_rules),
        )
        .route("/reversible-redaction/test", post(test_credentials))
        .route(
            "/reversible-redaction/custom-rules",
            get(list_custom_credential_rules).post(create_custom_credential_rule),
        )
        .route(
            "/reversible-redaction/custom-rules/{id}",
            put(update_custom_credential_rule).delete(delete_custom_credential_rule),
        )
        .route(
            "/reversible-redaction/discoveries",
            get(credential_discoveries),
        )
        .route(
            "/reversible-redaction/discoveries/{id}/hits/{index}",
            get(credential_discovery_hit),
        )
        .route(
            "/reversible-redaction/discoveries/{id}/reuses",
            get(credential_discovery_reuses),
        )
        .route("/observations/interactions", get(interaction_forest))
        .route("/observations/contents", get(observation_contents))
        .route("/observations/interactions/{id}", get(interaction_detail))
        .route(
            "/observations/interactions/{id}/events",
            get(interaction_events),
        )
        .route(
            "/observations/interactions/changes",
            post(interaction_changes),
        )
        .route("/observations/rejections", get(rejection_list))
        .route("/observations/client-errors", get(client_error_list))
        .route(
            "/observations/client-error-groups",
            get(client_error_groups),
        )
        .route(
            "/observations/client-errors/{kind}/{id}",
            get(client_error_detail),
        )
        .route("/observations/upstream-errors", get(upstream_error_list))
        .route(
            "/observations/upstream-errors/{id}",
            get(upstream_error_detail),
        )
        .route("/observations/rejections/{id}", get(rejection_detail))
        .route("/observations/events", get(observation_events))
        .route(
            "/observations/interactions/{id}/live",
            get(interaction_live),
        )
        .route(
            "/observations/debug",
            get(observation_debug).delete(clear_observation_debug),
        )
        .route("/observations/platform-errors", get(platform_error_list))
        .route(
            "/observations/platform-errors/{id}",
            get(platform_error_detail),
        )
        .route(
            "/observations/platform-errors/{id}/debug-bundle-tickets",
            post(issue_platform_error_bundle_ticket),
        )
        .route(
            "/observations/history",
            axum::routing::delete(clear_observation_history),
        )
        .route(
            "/observations/interactions/{id}/debug-bundle-tickets",
            post(issue_interaction_bundle_ticket),
        )
        .route(
            "/observations/rejections/{id}/debug-bundle-tickets",
            post(issue_rejection_bundle_ticket),
        )
        .route("/stats/overview", get(stats_overview))
        .route("/stats/runtime-resources", get(stats::runtime_resources))
        .route("/stats/series", get(stats_series))
        .route("/stats/models", get(stats_by_model))
        .route("/stats/providers", get(stats_by_provider))
        .route("/stats/workers", get(stats_by_worker))
        .route("/stats/api-keys", get(stats_by_api_key))
        .route("/stats/sources", get(stats_by_source))
        .route("/stats/projects", get(stats_by_project))
        .route(
            "/performance/recording",
            get(performance::recording_state).put(performance::update_recording_state),
        )
        .route("/performance/snapshot", get(performance::metrics))
        .route("/performance/timeline", get(performance::timeline))
        .route("/performance/export", get(performance::export))
        .route("/provider-allowances", get(list_provider_allowances))
        .route(
            "/provider-allowances/{provider_id}",
            get(get_provider_allowance),
        )
        .route(
            "/provider-allowances/{provider_id}/refresh",
            post(refresh_provider_allowance),
        )
        .route(
            "/provider-allowances/{provider_id}/reset",
            post(reset_provider_allowance),
        )
        .route(
            "/provider-allowances/{provider_id}/guards",
            put(replace_provider_allowance_guards),
        )
        .route("/updates", get(get_updates))
        .route("/updates/notes", get(get_update_notes))
        .route("/updates/check", post(check_updates))
        .route("/updates/channel", put(set_update_channel))
        .route("/updates/skipped-version", put(set_skipped_update_version))
        .merge(account_preferences::routes())
        .route("/settings/outbound-proxy/system", get(get_system_proxy))
        .route("/settings/outbound-proxy/probe", post(probe_outbound_proxy))
        .route("/settings/{key}", get(get_setting).put(set_setting))
        .route("/instance-window", get(instance_window))
        .route("/status", get(get_status))
}

fn fixed_public() -> FixedRoutes {
    FixedRoutes::default()
        .route(
            "/connect-clients/prompts/{ticket}",
            get(connect_clients::read_prompt),
        )
        .route(
            "/connect-clients/prompts/{ticket}/files/{index}",
            get(connect_clients::download_file),
        )
        .route(
            "/connect-clients/prompts/{ticket}/key",
            post(connect_clients::claim_key),
        )
        .route(
            "/catalog/providers/{provider_id}/logo",
            get(catalog_logo_handler),
        )
        .route(
            "/observations/debug-bundles/{ticket}",
            get(consume_bundle_ticket),
        )
}

fn create_router_inner(
    gateway: Gateway,
    auth: Option<AdminHttpState>,
    capability_provider: Arc<dyn CapabilityProvider>,
    registry: Option<crate::operations::RegisteredOperations>,
    extra_admin_routes: Option<Router<Gateway>>,
    extra_public_routes: Option<Router>,
) -> Router {
    let oauth_callbacks = OAuthCallbackManager::new(gateway.clone());
    let static_routes = match registry {
        Some(registered) => registered.0,
        None => operations().build().expect("invalid built-in operations").0,
    };
    let mut api = fixed_admin().router.layer(Extension(oauth_callbacks));
    // 静态注册器不与旧 extra_admin_routes / extra_public_routes 交叉预检。
    // 专业版迁移时同一路径只能挂载一次，否则 Axum 合并时会 panic。
    if let Some(extra_admin) = extra_admin_routes {
        api = api.merge(extra_admin);
    }
    let mut api = api.with_state(gateway.clone());
    let auth_mode = auth
        .as_ref()
        .map(|state| state.auth_provider.auth_mode())
        .unwrap_or("single_admin");
    let capabilities_route = Router::new().route(
        CAPABILITIES,
        get({
            let provider = Arc::clone(&capability_provider);
            move || {
                let provider = Arc::clone(&provider);
                async move {
                    let snapshot = provider.capabilities();
                    let mut capabilities = snapshot.capabilities;
                    capabilities.sort();
                    capabilities.dedup();
                    Json(CapabilitiesResponse {
                        edition: snapshot.edition,
                        license_tier: snapshot.license_tier,
                        license_status: snapshot.license_status,
                        capabilities,
                        degraded_reason: snapshot.degraded_reason,
                        auth_mode: auth_mode.to_string(),
                    })
                }
            }
        }),
    );
    api = api.merge(capabilities_route);
    // Catalog logos are public assets. Debug bundle downloads are separately authorized
    // by a single-use opaque ticket so browser navigation never exposes Admin credentials.
    let mut public_api = fixed_public().router.with_state(gateway.clone());
    if let Some(auth_state) = auth.clone() {
        let grants = stravia_admin::identity::cli::CliAuth::new(
            gateway.storage.clone(),
            auth_state.auth_provider.clone(),
            auth_state.authorizer.clone(),
        );
        api = api.merge(cli::devices_router(grants.clone()));
        public_api = public_api.merge(cli_tools::router(grants.clone(), gateway.clone()));
        if auth_state.mode == crate::AdminMode::Server {
            let flow = stravia_admin::identity::cli::device::DeviceFlow::new(grants.clone());
            api = api
                .merge(cli::browser_router(grants.clone()))
                .merge(cli::device::browser_router(flow.clone()));
            public_api = public_api
                .merge(cli::client_router(grants))
                .merge(cli::device::client_router(flow));
        }
    }
    let protect = |routes: Router| match &auth {
        Some(state) => routes
            .layer(Extension(state.authorizer.clone()))
            .layer(middleware::from_fn_with_state(state.clone(), require_admin)),
        None => routes,
    };
    let api = protect(api).merge(
        protect(static_routes.with_state(gateway.clone()))
            .layer(middleware::from_fn(crate::operations::normalize_failure)),
    );
    if let Some(state) = &auth {
        public_api = public_api.merge(cli_admin::router(gateway.clone(), state));
    }
    if let Some(extra_public) = extra_public_routes {
        public_api = public_api.merge(extra_public);
    }

    // Health probes are unauthenticated so K8s/load-balancers can reach them
    // without an admin token.
    let health_routes = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .with_state(gateway);

    let mut router = Router::new()
        .merge(health_routes)
        .nest("/api/v1", public_api.merge(api));
    if let Some(auth) = auth {
        router = router.merge(auth_router(auth));
    }
    router
}

async fn healthz_handler() -> impl IntoResponse {
    (StatusCode::OK, r#"{"status":"ok"}"#)
}

fn strip_weak_etag_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// `If-None-Match` 是否命中给定的（带引号的）ETag；按 RFC 9110 §13.1.2 做弱比较，
/// 兼容反向代理在压缩响应时自动将强 ETag 改写为弱 ETag（`W/"..."`）；目录与观测正文端点共用。
fn request_matches_etag(request_headers: &HeaderMap, etag: &str) -> bool {
    let target = strip_weak_etag_prefix(etag.trim());
    request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let trimmed = candidate.trim();
                trimmed == "*" || strip_weak_etag_prefix(trimmed) == target
            })
        })
}

async fn readyz_handler(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.storage.bootstrap().health().await {
        Ok(h) if h.can_connect && h.schema_compatible => (StatusCode::OK, r#"{"status":"ok"}"#),
        Ok(h) if h.can_connect => (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"status":"schema_pending"}"#,
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"status":"unavailable"}"#,
        ),
    }
}

mod api_keys;
mod credential_protection;
mod media_generation;
mod models;
mod observations;
mod projects;
mod providers;
mod settings;
mod stats;
mod status;
mod updates;
mod vendor_plugins;
mod web;
mod workers;

use api_keys::*;
use credential_protection::*;
use media_generation::*;
use models::*;
use observations::*;
use projects::*;
use providers::*;
use settings::*;
use stats::*;
use status::*;
use updates::*;
use web::*;

#[cfg(test)]
mod history_recall_catalog_tests;
#[cfg(test)]
mod project_features_tests;
#[cfg(test)]
mod project_observability_tests;
#[cfg(test)]
mod project_redaction_tests;
#[cfg(test)]
mod projects_tests;
#[cfg(test)]
mod tests;
