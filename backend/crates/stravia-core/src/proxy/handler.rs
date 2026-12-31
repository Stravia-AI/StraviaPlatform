//! Ingress handlers that remain in the legacy handler module.
//!
//! The full proxy pipeline lives in `proxy/dispatcher.rs`.
//! Old ingress handlers (`openai_proxy`, `anthropic_proxy`, etc.) have been
//! replaced by `proxy/ingress/*.rs` thin shells wired directly in `server.rs`.
//!
//! Read-only model discovery endpoints that do not go through the proxy pipeline:
//! `models_list` (`/v1/models`), `codex_models_list` (`/codex/models`), and
//! `antigravity_models_list` (`/antigravity/models`), `omp_models_list` (`/omp/models`).

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};

use crate::Gateway;

use crate::connect_client_apply::{ConnectClientModel, antigravity_catalog, codex_catalog};
use crate::db::models::RoutePurpose;
use crate::error::GatewayError;
use crate::proxy::security::{ClientCredential, Security};

// ── GET /v1/models ────────────────────────────────────────────────────────────

pub async fn models_list(State(gw): State<Gateway>, headers: HeaderMap) -> Response {
    let credential = ClientCredential::from_inference_headers(&headers);
    let access = match Security::new(gw.storage.auth())
        .model_catalog_access(&credential)
        .await
    {
        Ok(visible) => visible,
        Err(error) => return error.render(None),
    };

    // 缓存保存路由配置，不包含模型规格。只投影当前 Key 可见的路由，无锁读取快照。
    let mut routes = gw
        .model_cache
        .load()
        .models()
        .iter()
        .filter(|model| access.allows(model.id.as_str()))
        .filter(|model| !matches!(model.purpose, Some(RoutePurpose::WebSearch)))
        .filter(|model| !model.model_id.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>();
    let specs = match gw
        .admin_runtime()
        .project_public_catalog(&gw, &mut routes)
        .await
    {
        Ok(specs) => specs,
        Err(error) => return GatewayError::internal(error).render(None),
    };
    // 直连发现不依赖工具开关；资格验证只使用本次可见路由和同一批规格。
    let image_tools =
        match crate::media_generation::config::catalog_image_tools(&gw, &access, &routes, &specs)
            .await
        {
            Ok(images) => images,
            Err(error) => return GatewayError::internal(error).render(None),
        };
    routes.sort_by(|left, right| {
        left.effective_display_name()
            .cmp(right.effective_display_name())
            .then_with(|| left.model_id.trim().cmp(right.model_id.trim()))
    });

    let data = routes
        .into_iter()
        .map(|model| {
            serde_json::json!({
                "id": model.model_id.trim(),
                "display_name": model.effective_display_name(),
                "object": "model",
                "created": 0,
                "owned_by": "Stravia",
                "stravia": catalog_metadata(&ConnectClientModel::from(&model), access.media_understanding(), image_tools.contains(model.model_id.trim()))
            })
        })
        .collect::<Vec<_>>();

    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(serde_json::json!({"object": "list", "data": data})),
    )
        .into_response()
}

fn catalog_metadata(
    model: &ConnectClientModel,
    transparent_images: bool,
    image_tool: bool,
) -> serde_json::Value {
    use serde_json::json;
    let mut meta = json!({});
    if let Some(purpose) = model.purpose {
        meta["purpose"] = json!(purpose.as_str());
    }
    if let Some(context) = model.context_window.filter(|v| *v > 0) {
        meta["context_window"] = context.into();
    }
    if let Some(limit) = model.effective_max_output_tokens() {
        meta["max_output_tokens"] = limit.into();
    }
    if model.purpose == Some(RoutePurpose::Inference) {
        meta["input_modalities"] = json!(crate::connect_client_apply::input_modalities(
            model,
            transparent_images
        ));
        let levels = &model.supported_thinking_levels;
        if !levels.is_empty() {
            meta["thinking"] = json!({"levels": levels});
            if let Some(default) = model
                .default_thinking_level
                .as_ref()
                .filter(|level| level.as_str() != "off" && levels.contains(level))
            {
                meta["thinking"]["default_level"] = json!(default);
            }
        }
        if model.supports_remote_compaction {
            meta["capabilities"] = json!({"remote_compaction": true});
        }
    } else if model.purpose == Some(RoutePurpose::ImageGeneration) && image_tool {
        meta["capabilities"] = json!({"image_generation_tool": true});
    }
    meta
}

async fn load_catalog_models(
    gw: &Gateway,
    headers: &HeaderMap,
    with_compaction: bool,
) -> Result<
    (
        crate::proxy::security::ModelCatalogAccess,
        Vec<ConnectClientModel>,
    ),
    Box<Response>,
> {
    let credential = ClientCredential::from_inference_headers(headers);
    let access = Security::new(gw.storage.auth())
        .model_catalog_access(&credential)
        .await
        .map_err(|error| Box::new(error.render(None)))?;

    let routes = gw
        .admin_runtime()
        .client_routes(gw, &access, with_compaction)
        .await
        .map_err(|error| Box::new(GatewayError::internal(error).render(None)))?;

    let models = routes
        .iter()
        .map(ConnectClientModel::from)
        .collect::<Vec<_>>();
    Ok((access, models))
}

// ── GET /codex/models ─────────────────────────────────────────────────────────

/// Codex `model_catalog_url` 端点：返回 `{"models": [ModelInfo, ...]}`，不是 `/v1/models` 的 `{"data": [...]}`。
///
/// 认证与可见范围同 `/v1/models`。Codex 只能用文本输出的 Route 做对话，其余 Route 不进入目录。
/// 401/403 会让 Codex 清空目录，所以认证失败按原状态码返回，不降级为空目录。
pub async fn codex_models_list(State(gw): State<Gateway>, headers: HeaderMap) -> Response {
    let (access, models) = match load_catalog_models(&gw, &headers, false).await {
        Ok(loaded) => loaded,
        Err(response) => return *response,
    };
    Json(codex_catalog(&models, access.media_understanding())).into_response()
}

/// GET /omp/models：按当前 Key 的项目范围返回 Responses 模型及受项目生图开关门控的图片模型；鉴权与投影失败不返回空目录。
pub async fn omp_models_list(State(gw): State<Gateway>, headers: HeaderMap) -> Response {
    let (access, models) = match load_catalog_models(&gw, &headers, true).await {
        Ok(loaded) => loaded,
        Err(response) => return *response,
    };
    let image_models =
        match crate::media_generation::config::eligible_image_routes_for_access(&gw, &access).await
        {
            Ok(routes) => routes.unwrap_or_default(),
            Err(error) => return GatewayError::internal(error).render(None),
        };
    let mut catalog =
        crate::connect_client_apply::omp_catalog(&models, access.media_understanding());
    catalog["imageModels"] = serde_json::json!(
        image_models
            .into_iter()
            .map(|route| {
                serde_json::json!({
                    "id": route.id,
                    "name": route.name.as_deref().unwrap_or(route.id.as_str()),
                })
            })
            .collect::<Vec<_>>()
    );
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(catalog),
    )
        .into_response()
}

// ── GET /antigravity/models ───────────────────────────────────────────────────

/// Antigravity `models.listSource` 端点：返回 `{"list": [ModelEntry, ...]}`。
///
/// 认证与可见范围同 `/codex/models`；Antigravity 客户端与 `agy` CLI 共用此实时目录。
pub async fn antigravity_models_list(State(gw): State<Gateway>, headers: HeaderMap) -> Response {
    let (access, models) = match load_catalog_models(&gw, &headers, false).await {
        Ok(loaded) => loaded,
        Err(response) => return *response,
    };
    Json(antigravity_catalog(&models, access.media_understanding())).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::{HeaderValue, header};

    use super::*;
    use crate::db::models::{
        CreateProvider, CreateRoute, CreateTarget, ProviderCredentialInput, ProviderSourceInput,
        RouteConfig,
    };
    use crate::provider_models::CreateManualProviderModel;

    #[test]
    fn catalog_metadata_keeps_exact_thinking_levels_and_only_known_capabilities() {
        let mut model = ConnectClientModel {
            model_id: "chat".into(),
            display_name: "Chat".into(),
            purpose: Some(RoutePurpose::Inference),
            supported_thinking_levels: vec!["off".into(), "high".into(), "max".into()],
            default_thinking_level: Some("high".into()),
            supports_image_input: false,
            supports_remote_compaction: true,
            context_window: None,
            max_output_tokens: Some(0),
        };
        assert_eq!(
            catalog_metadata(&model, false, true),
            serde_json::json!({
                "purpose":"inference", "input_modalities":["text"],
                "thinking":{"levels":["off","high","max"],"default_level":"high"},
                "capabilities":{"remote_compaction":true}
            })
        );
        model.supported_thinking_levels.remove(0);
        model.default_thinking_level = Some("off".into());
        assert_eq!(
            catalog_metadata(&model, false, false)["thinking"],
            serde_json::json!({"levels":["high","max"]})
        );
        model.purpose = Some(RoutePurpose::ImageGeneration);
        assert_eq!(
            catalog_metadata(&model, true, true),
            serde_json::json!({
                "purpose":"image_generation", "capabilities":{"image_generation_tool":true}
            })
        );
    }

    async fn listed_model_ids(response: Response) -> Vec<String> {
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("models response body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("models response JSON");
        value["data"]
            .as_array()
            .expect("models data")
            .iter()
            .filter_map(|model| model["id"].as_str().map(ToOwned::to_owned))
            .collect()
    }

    async fn listed_models(response: Response) -> Vec<serde_json::Value> {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "private, no-store"
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("models response body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("models response JSON");
        assert_eq!(value["object"], "list");
        value["data"].as_array().expect("models data").clone()
    }

    #[tokio::test]
    async fn models_list_requires_a_valid_bound_api_key() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let config = crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        };
        let gateway = Gateway::new(config).await.expect("gateway init");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Models list provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "provider-secret".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");
        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                "provider-model",
                CreateManualProviderModel {
                    metadata: serde_json::json!({
                        "id": "provider-model",
                        "name": "provider-model",
                        "modalities": {"input": ["text"], "output": ["text"]},
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("Provider Model");
        let create_model = |model_id: &str, display_name: Option<&str>| CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: model_id.into(),
            display_name: display_name.map(ToOwned::to_owned),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "provider-model".into(),
                enabled: true,
                priority: Some(1),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        };
        let unbound = gateway
            .admin()
            .create_model(create_model("unbound-model", Some("Shared label")))
            .await
            .expect("unbound model");
        let bound = gateway
            .admin()
            .create_model(create_model("bound-model", Some("Shared label")))
            .await
            .expect("bound model");
        gateway
            .admin()
            .create_model(create_model("unnamed-model", None))
            .await
            .expect("unnamed model");
        let project = gateway
            .admin()
            .create_project(crate::db::models::CreateProject {
                name: "Models list project".into(),
                model_ids: vec![bound.id.clone().into()],
                ..Default::default()
            })
            .await
            .expect("restricted project");
        let key = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: Some(project.id.clone()),
                key: None,
                name: "Models list key".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .expect("API key");

        let missing = models_list(State(gateway.clone()), HeaderMap::new()).await;
        assert_eq!(missing.status(), axum::http::StatusCode::UNAUTHORIZED);

        let mut invalid_headers = HeaderMap::new();
        invalid_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer invalid"),
        );
        let invalid = models_list(State(gateway.clone()), invalid_headers).await;
        assert_eq!(invalid.status(), axum::http::StatusCode::UNAUTHORIZED);

        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", key.token)).expect("auth header"),
        );
        let security = Security::new(gateway.storage.auth());
        let principal = stravia_runtime_contract::Principal::new(key.id.clone());
        security
            .authorize_principal_model(&principal, &bound)
            .await
            .expect("bound model authorization");
        assert!(matches!(
            security
                .authorize_principal_model(&principal, &unbound)
                .await,
            Err(crate::error::GatewayError::Forbidden {
                reason: crate::error::AccessDenial::ModelNotAllowed
            })
        ));
        assert_eq!(
            listed_model_ids(models_list(State(gateway.clone()), valid_headers.clone()).await)
                .await,
            ["bound-model"]
        );
        let listed =
            listed_models(models_list(State(gateway.clone()), valid_headers.clone()).await).await;
        assert_eq!(listed[0]["display_name"], "Shared label");
        gateway
            .admin()
            .update_project(
                &project.id,
                crate::db::models::UpdateProject {
                    model_ids: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await
            .expect("restrict to zero models");
        assert!(matches!(
            security.authorize_principal_model(&principal, &bound).await,
            Err(crate::error::GatewayError::Forbidden {
                reason: crate::error::AccessDenial::ModelNotAllowed
            })
        ));
        assert!(
            listed_model_ids(models_list(State(gateway.clone()), valid_headers.clone()).await)
                .await
                .is_empty(),
            "restricted key with zero bound models must see zero models"
        );
        gateway
            .admin()
            .update_project(
                &project.id,
                crate::db::models::UpdateProject {
                    allow_all_models: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("allow every model");
        security
            .authorize_principal_model(&principal, &unbound)
            .await
            .expect("unrestricted key authorizes a model");
        assert_eq!(
            listed_model_ids(models_list(State(gateway.clone()), valid_headers.clone()).await)
                .await,
            ["bound-model", "unbound-model", "unnamed-model"]
        );
        let listed =
            listed_models(models_list(State(gateway.clone()), valid_headers.clone()).await).await;
        assert_eq!(
            listed
                .iter()
                .map(|model| model["display_name"].as_str().expect("display name"))
                .collect::<Vec<_>>(),
            ["Shared label", "Shared label", "unnamed-model"],
            "duplicate display names must not collapse distinct Model IDs"
        );

        let targets = bound
            .targets
            .iter()
            .map(|target| {
                let mut created = crate::db::models::CreateTarget::from_target_config(target);
                for row in &mut created.thinking_level_map {
                    row.control = stravia_runtime_contract::thinking::TargetThinkingControl::Hidden;
                }
                created
            })
            .collect();
        gateway
            .admin()
            .update_model(
                &bound.model_id,
                crate::db::models::UpdateRoute {
                    targets: Some(targets),
                    ..Default::default()
                },
            )
            .await
            .expect("close every Thinking Level");
        let listed =
            listed_models(models_list(State(gateway.clone()), valid_headers.clone()).await).await;
        assert_eq!(listed[0]["stravia"]["purpose"], "inference");
        assert!(listed[0]["stravia"].get("max_output_tokens").is_none());
        assert!(listed[0]["stravia"].get("thinking").is_none());
        assert!(
            !listed[0]
                .as_object()
                .unwrap()
                .keys()
                .any(|key| key.starts_with("stravia:"))
        );

        gateway
            .admin()
            .update_api_key(
                &key.id,
                crate::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: None,
                    is_enabled: Some(false),
                    history_recall_enabled: None,
                    transparent_injection_enabled: None,
                    expires_at: None,
                    spend_reset_policy: None,
                    spend_limit: None,
                },
            )
            .await
            .expect("disable API key");
        let disabled = models_list(State(gateway.clone()), valid_headers.clone()).await;
        assert_eq!(disabled.status(), axum::http::StatusCode::FORBIDDEN);

        gateway
            .admin()
            .update_api_key(
                &key.id,
                crate::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: None,
                    is_enabled: Some(true),
                    history_recall_enabled: None,
                    transparent_injection_enabled: None,
                    expires_at: Some(Some("2000-01-01T00:00:00Z".into())),
                    spend_reset_policy: None,
                    spend_limit: None,
                },
            )
            .await
            .expect("expire API key");
        let expired = models_list(State(gateway), valid_headers).await;
        assert_eq!(expired.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn models_list_rejects_when_authentication_is_unavailable() {
        let storage = std::sync::Arc::new(crate::storage::MemoryStorage::new(
            Vec::new(),
            vec![RouteConfig {
                purpose: Some(crate::db::models::RoutePurpose::Inference),
                web_search_bound: false,
                id: "model-id".into(),
                model_id: "model".into(),
                display_name: None,
                balance: "traffic_equalization".into(),

                is_enabled: true,
                created_at: "2000-01-01T00:00:00Z".into(),
                supported_thinking_levels: Vec::new(),
                context_window: None,
                max_output_tokens: None,
                supports_image_input: false,
                supports_remote_compaction: false,
                targets: Vec::new(),
                default_thinking_level: None,
                billing: None,
            }],
            Vec::new(),
        ));
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let config = crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        };
        let gateway = crate::Gateway::builder(config)
            .storage(storage)
            .build()
            .await
            .expect("gateway");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer unavailable"),
        );

        let response = models_list(State(gateway), headers).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    async fn catalog_models(response: Response) -> Vec<serde_json::Value> {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("client catalog body");
        let catalog: serde_json::Value =
            serde_json::from_slice(&body).expect("client catalog JSON");
        catalog["models"]
            .as_array()
            .expect("client catalog models")
            .clone()
    }

    #[tokio::test]
    async fn codex_models_list_projects_the_keys_text_routes_with_provider_model_specs() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let config = crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        };
        let gateway = Gateway::new(config).await.expect("gateway init");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Codex catalog provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "provider-secret".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");
        for (upstream, context, input, output) in [
            (
                "vision-upstream",
                200_000,
                ["text", "image"].as_slice(),
                "text",
            ),
            ("text-upstream", 64_000, ["text"].as_slice(), "text"),
            ("image-upstream", 4_000, ["text"].as_slice(), "image"),
        ] {
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    upstream,
                    CreateManualProviderModel {
                        metadata: serde_json::json!({
                            "id": upstream,
                            "name": upstream,
                            "limit": {"context": context, "output": 8_000},
                            "modalities": {"input": input, "output": [output]},
                        }),
                        template_id: None,
                    },
                )
                .await
                .expect("Provider Model");
        }
        let mut routes = std::collections::BTreeMap::new();
        for (model_id, display_name, upstream, modality) in [
            (
                "vision-route",
                Some("Vision"),
                "vision-upstream",
                crate::db::models::RoutePurpose::Inference,
            ),
            (
                "text-route",
                None,
                "text-upstream",
                crate::db::models::RoutePurpose::Inference,
            ),
            (
                "image-route",
                None,
                "image-upstream",
                crate::db::models::RoutePurpose::ImageGeneration,
            ),
            (
                "unbound-route",
                None,
                "text-upstream",
                crate::db::models::RoutePurpose::Inference,
            ),
        ] {
            let route = gateway
                .admin()
                .create_model(CreateRoute {
                    purpose: modality,
                    model_id: model_id.into(),
                    display_name: display_name.map(ToOwned::to_owned),
                    balance: Some("traffic_equalization".into()),
                    targets: vec![CreateTarget {
                        provider_id: provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: upstream.into(),
                        enabled: true,
                        priority: Some(1),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    }],
                    default_thinking_level: None,
                    billing: None,
                })
                .await
                .expect("Route");
            routes.insert(model_id, route);
        }
        let project = gateway
            .admin()
            .create_project(crate::db::models::CreateProject {
                name: "Catalog project".into(),
                model_ids: ["vision-route", "text-route", "image-route"]
                    .into_iter()
                    .map(|name| routes[name].id.clone().into())
                    .collect(),
                ..Default::default()
            })
            .await
            .expect("catalog project");
        let create_key = |name: &str, media_understanding: bool| crate::db::models::CreateApiKey {
            project_id: Some(project.id.clone()),
            key: None,
            name: name.into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: media_understanding,
            spend_reset_policy: None,
            spend_limit: None,
        };
        let plain_key = gateway
            .admin()
            .create_api_key(create_key("Codex plain key", false))
            .await
            .expect("plain API key");
        let media_key = gateway
            .admin()
            .create_api_key(create_key("Codex media key", true))
            .await
            .expect("media API key");
        let headers_for = |key: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {key}")).expect("auth header"),
            );
            headers
        };

        assert_eq!(
            codex_models_list(State(gateway.clone()), HeaderMap::new())
                .await
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            codex_models_list(State(gateway.clone()), headers_for("invalid"))
                .await
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );

        let listed =
            listed_models(models_list(State(gateway.clone()), headers_for(&plain_key.token)).await)
                .await;
        let vision = &listed[0]["stravia"];
        assert_eq!(vision["max_output_tokens"], 8_000);
        assert_eq!(vision["context_window"], 200_000);
        assert_eq!(
            vision["input_modalities"],
            serde_json::json!(["text", "image"])
        );
        let image = &listed[1]["stravia"];
        assert_eq!(image["purpose"], "image_generation");
        assert!(image.get("input_modalities").is_none());
        assert!(image.get("capabilities").is_none());
        assert_eq!(
            listed[2]["stravia"]["input_modalities"],
            serde_json::json!(["text"])
        );
        let bridged =
            listed_models(models_list(State(gateway.clone()), headers_for(&media_key.token)).await)
                .await;
        assert_eq!(
            bridged[2]["stravia"]["input_modalities"],
            vision["input_modalities"]
        );
        let models = catalog_models(
            codex_models_list(State(gateway.clone()), headers_for(&plain_key.token)).await,
        )
        .await;
        assert_eq!(
            models
                .iter()
                .map(|model| model["slug"].as_str().expect("slug"))
                .collect::<Vec<_>>(),
            ["vision-route", "text-route"],
            "only the key's text-output Routes, ordered by display name"
        );
        assert_eq!(models[0]["display_name"], "Vision");
        assert_eq!(models[0]["priority"], 0);
        assert_eq!(models[1]["priority"], 1);
        assert_eq!(models[0]["context_window"], 200_000);
        assert_eq!(models[1]["context_window"], 64_000);
        assert_eq!(
            models[0]["input_modalities"],
            serde_json::json!(["text", "image"])
        );
        assert_eq!(models[1]["input_modalities"], serde_json::json!(["text"]));

        let models = catalog_models(
            codex_models_list(State(gateway.clone()), headers_for(&media_key.token)).await,
        )
        .await;
        assert_eq!(
            models[1]["input_modalities"],
            serde_json::json!(["text", "image"]),
            "Media Understanding injection lets text-only Routes accept images"
        );

        assert_eq!(
            antigravity_models_list(State(gateway.clone()), HeaderMap::new())
                .await
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            antigravity_models_list(State(gateway.clone()), headers_for("invalid"))
                .await
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );

        let agy_body = to_bytes(
            antigravity_models_list(State(gateway.clone()), headers_for(&plain_key.token))
                .await
                .into_body(),
            usize::MAX,
        )
        .await
        .expect("Antigravity catalog body");
        let agy_catalog: serde_json::Value =
            serde_json::from_slice(&agy_body).expect("Antigravity catalog JSON");
        let agy_models = agy_catalog["list"].as_array().expect("Antigravity list");
        assert_eq!(
            agy_models
                .iter()
                .map(|model| model["modelId"].as_str().expect("modelId"))
                .collect::<Vec<_>>(),
            ["vision-route", "text-route"]
        );
        assert_eq!(agy_models[0]["displayName"], "Vision");
        assert_eq!(agy_models[0]["maxTokens"], 200_000);
        assert_eq!(agy_models[0]["maxOutputTokens"], 8_000);
        assert_eq!(agy_models[0]["supportsImages"], true);
        assert_eq!(agy_models[1]["maxTokens"], 64_000);
        assert_eq!(agy_models[1]["maxOutputTokens"], 8_000);
        assert_eq!(agy_models[1]["supportsImages"], false);

        let agy_media_body = to_bytes(
            antigravity_models_list(State(gateway.clone()), headers_for(&media_key.token))
                .await
                .into_body(),
            usize::MAX,
        )
        .await
        .expect("Antigravity media catalog body");
        let agy_media_catalog: serde_json::Value =
            serde_json::from_slice(&agy_media_body).expect("Antigravity media catalog JSON");
        assert_eq!(agy_media_catalog["list"][1]["supportsImages"], true);

        let catalog = |key: &str| omp_models_list(State(gateway.clone()), headers_for(key));
        assert_eq!(
            catalog("invalid").await.status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        let models = catalog_models(catalog(&plain_key.token).await).await;
        assert_eq!(
            models
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["vision-route", "text-route"]
        );
        assert_eq!(models[0]["contextWindow"], 200_000);
        assert_eq!(models[0]["maxTokens"], 8_000);
        assert_eq!(models[0]["maxOutputTokens"], 8_000);
        assert_eq!(models[0]["imageCountBudget"], 20);
        assert!(models[1].get("imageCountBudget").is_none());
        assert_eq!(
            catalog_models(catalog(&media_key.token).await).await[1]["imageCountBudget"],
            20
        );
        // 启用目标通过别名命中。同一 Provider 的停用模型故意留下不可解码的规格，
        // 无条件解码整家清单会导致列表失败。
        let mut writer = gateway.sqlite_pool().unwrap().begin_write().await.unwrap();
        sqlx::query("INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json) VALUES (?, 'disabled', 'manual', 'present', ?), (?, 'larger', 'manual', 'present', ?)")
            .bind(&provider.id).bind(serde_json::json!({"id":1}).to_string()).bind(&provider.id)
            .bind(serde_json::json!({"id":"larger","limit":{"output":32000}}).to_string())
            .execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
        {
            let mut models = gateway.model_cache.load().models().to_vec();
            let route = models
                .iter_mut()
                .find(|r| r.model_id.as_str() == "vision-route")
                .unwrap();
            for (model, enabled) in [("disabled", false), ("LARGER", true)] {
                let mut target = route.targets[0].clone();
                target.destination = crate::db::identity::TargetDestination::new(
                    provider.id.clone().into(),
                    model.into(),
                );
                target.enabled = enabled;
                route.targets.push(target);
            }
            gateway.store_model_cache(crate::router::RouteCache::from_models(models));
        }
        let listed =
            listed_models(models_list(State(gateway.clone()), headers_for(&plain_key.token)).await)
                .await;
        assert!(listed.iter().any(
            |row| row["id"] == "vision-route" && row["stravia"]["max_output_tokens"] == 32_000
        ));
        gateway
            .admin()
            .update_project(
                &project.id,
                crate::db::models::UpdateProject {
                    model_ids: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await
            .expect("revoke");
        assert!(
            catalog_models(catalog(&plain_key.token).await)
                .await
                .is_empty()
        );
        // 未启用媒体生成图片开关，以及启用但无授权生图 Route 时，/omp/models 均返回空 imageModels。
        let body = to_bytes(catalog(&plain_key.token).await.into_body(), usize::MAX)
            .await
            .expect("omp catalog body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("omp catalog json");
        assert_eq!(parsed["imageModels"], serde_json::json!([]));
        gateway
            .admin()
            .update_media_generation_config(crate::media_generation::MediaGenerationConfig {
                image: crate::media_generation::ImageGenerationConfig { enabled: true },
                speech: crate::media_generation::SpeechGenerationConfig { enabled: false },
            })
            .await
            .expect("enable image generation");
        let body = to_bytes(catalog(&plain_key.token).await.into_body(), usize::MAX)
            .await
            .expect("omp catalog body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("omp catalog json");
        assert_eq!(parsed["imageModels"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn v1_models_exposes_audio_purposes_while_codex_models_remains_inference_only() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let config = crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        };
        let gateway = Gateway::new(config).await.expect("gateway init");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Models Visibility Provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::ApiKey {
                    value: "provider-secret".into(),
                },
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");
        for (upstream, meta) in [
            (
                "inf-model",
                serde_json::json!({"id":"inf-model","modalities":{"input":["text"],"output":["text"]}}),
            ),
            (
                "img-model",
                serde_json::json!({"id":"img-model","modalities":{"input":["text"],"output":["image"]}}),
            ),
            (
                "tts-model",
                serde_json::json!({"id":"tts-model","modalities":{"input":["text"],"output":["audio"]},"capabilities":["audio_speech"]}),
            ),
            (
                "stt-model",
                serde_json::json!({"id":"stt-model","modalities":{"input":["audio"],"output":["text"]},"capabilities":["audio_transcription"]}),
            ),
        ] {
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    upstream,
                    CreateManualProviderModel {
                        metadata: meta,
                        template_id: None,
                    },
                )
                .await
                .expect("provider model");
        }

        // Also register a Worker with ready TTS + STT models to mount WorkerEngine targets.
        let worker = gateway
            .storage
            .workers()
            .create_worker(stravia_worker::CreateWorker {
                deployment_mode: stravia_worker_contract::DeploymentMode::Remote,
                name: "Audio Worker".into(),
                notes: String::new(),
                tags: Vec::new(),
                admin_state: stravia_worker_contract::WorkerAdminState::Active,
                node_policy: stravia_worker_contract::NodePolicy::default(),
                cost_config_json: None,
            })
            .await
            .expect("worker");
        gateway
            .storage
            .workers()
            .sync_worker_models(
                &worker.id,
                &[
                    stravia_worker::ReportedWorkerModel {
                        engine_id: "kokoro".into(),
                        model_id: "kokoro-82m".into(),
                        install_state: stravia_worker_contract::ModelInstallState::Ready,
                        capabilities: stravia_worker_contract::ModelCapabilityMetadata {
                            supported_purposes: vec![
                                stravia_worker_contract::ModelPurposeKind::AudioSpeech,
                            ],
                            ..Default::default()
                        },
                        source: None,
                        disk_bytes: 1024,
                        last_reported_at: 1_000,
                    },
                    stravia_worker::ReportedWorkerModel {
                        engine_id: "whisper".into(),
                        model_id: "large-v3".into(),
                        install_state: stravia_worker_contract::ModelInstallState::Ready,
                        capabilities: stravia_worker_contract::ModelCapabilityMetadata {
                            supported_purposes: vec![
                                stravia_worker_contract::ModelPurposeKind::AudioTranscription,
                            ],
                            ..Default::default()
                        },
                        source: None,
                        disk_bytes: 2048,
                        last_reported_at: 1_000,
                    },
                ],
                1_000,
            )
            .await
            .expect("sync worker models");

        let route_specs = [
            (
                "chat-route",
                RoutePurpose::Inference,
                CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "inf-model".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ),
            (
                "tts-route",
                RoutePurpose::AudioSpeech,
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker.id.clone()),
                    worker_engine_id: Some("kokoro".into()),
                    model: "kokoro-82m".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: Some(1_500),
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ),
            (
                "stt-route",
                RoutePurpose::AudioTranscription,
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker.id.clone()),
                    worker_engine_id: Some("whisper".into()),
                    model: "large-v3".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ),
            (
                "img-route",
                RoutePurpose::ImageGeneration,
                CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "img-model".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ),
        ];
        for (model_id, purpose, target) in route_specs {
            gateway
                .admin()
                .create_model(CreateRoute {
                    purpose,
                    model_id: model_id.into(),
                    display_name: None,
                    balance: Some("traffic_equalization".into()),
                    targets: vec![target],
                    default_thinking_level: None,
                    billing: None,
                })
                .await
                .expect("create route");
        }

        // Also seed a WebSearch route directly in cache/storage to verify exclusion from /v1/models and /codex/models.
        let search_route = gateway
            .storage
            .routes()
            .put(crate::db::models::PutRoute {
                id: None,
                model_id: "search-route".into(),
                display_name: None,
                purpose: Some(RoutePurpose::WebSearch),
                selection_strategy: "traffic_equalization".into(),
                is_enabled: true,
                targets: Some(vec![CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "inf-model".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                }]),
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("search route");
        let mut models = gateway.model_cache.load().models().to_vec();
        models.push(search_route);
        gateway.store_model_cache(crate::router::RouteCache::from_models(models));

        let api_key = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "All routes key".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .expect("api key");

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", api_key.token)).expect("auth header"),
        );

        let v1_models =
            listed_models(models_list(State(gateway.clone()), headers.clone()).await).await;
        let v1_ids: Vec<&str> = v1_models
            .iter()
            .map(|model| model["id"].as_str().expect("id"))
            .collect();
        assert_eq!(
            v1_ids,
            vec!["chat-route", "img-route", "stt-route", "tts-route"]
        );
        assert_eq!(v1_models[1]["stravia"]["purpose"], "image_generation");

        let codex_models = catalog_models(codex_models_list(State(gateway), headers).await).await;
        let codex_slugs: Vec<&str> = codex_models
            .iter()
            .map(|m| m["slug"].as_str().expect("slug"))
            .collect();
        assert_eq!(codex_slugs, vec!["chat-route"]);
    }

    #[tokio::test]
    async fn v1_models_clamps_max_output_tokens_to_context_window_for_mixed_and_single_targets() {
        let model = ConnectClientModel {
            model_id: "direct".into(),
            display_name: "Direct".into(),
            purpose: Some(RoutePurpose::Inference),
            supported_thinking_levels: Vec::new(),
            default_thinking_level: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            context_window: Some(272_000),
            max_output_tokens: Some(393_216),
        };
        assert_eq!(
            catalog_metadata(&model, false, false)["max_output_tokens"],
            272_000
        );

        let data_dir = tempfile::tempdir().expect("temp data dir");
        let gateway = Gateway::new(crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway init");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Clamp Provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("open-responses".into()),
                    base_url: "https://clamp.example/v1".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");

        // 直接写入 provider_models 以模拟上游同步导入（包含单目标 output > context 脏数据）
        let mut writer = gateway.sqlite_pool().unwrap().begin_write().await.unwrap();
        for (model_id, context, output) in [
            ("deepseek-v4.1-flash", 1_000_000_i64, 393_216_i64),
            ("gpt-6.3-astra", 272_000_i64, 128_000_i64),
            ("kimi-k2.7-code", 262_000_i64, 262_144_i64),
        ] {
            let meta = serde_json::json!({
                "id": model_id,
                "name": model_id,
                "limit": { "context": context, "output": output },
                "modalities": { "input": ["text"], "output": ["text"] }
            })
            .to_string();
            sqlx::query(
                "INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json, source_metadata_json) VALUES (?, ?, 'discovered', 'present', ?, ?)",
            )
            .bind(&provider.id)
            .bind(model_id)
            .bind(&meta)
            .bind(&meta)
            .execute(&mut *writer)
            .await
            .unwrap();
        }
        writer.commit().await.unwrap();

        let make_target = |model: &str| CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: model.into(),
            priority: Some(1),
            enabled: true,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        };
        gateway
            .admin()
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: "lead".into(),
                display_name: Some("Lead".into()),
                balance: Some("traffic_equalization".into()),
                targets: vec![
                    make_target("deepseek-v4.1-flash"),
                    make_target("gpt-6.3-astra"),
                ],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("lead route");
        gateway
            .admin()
            .create_model(CreateRoute {
                purpose: RoutePurpose::Inference,
                model_id: "kimi-single".into(),
                display_name: Some("Kimi".into()),
                balance: Some("traffic_equalization".into()),
                targets: vec![make_target("kimi-k2.7-code")],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("single route");

        let api_key = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "Clamp test key".into(),
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await
            .expect("api key");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", api_key.token)).expect("auth header"),
        );

        let listed = listed_models(models_list(State(gateway), headers).await).await;
        let lead = listed.iter().find(|row| row["id"] == "lead").expect("lead");
        assert_eq!(lead["stravia"]["context_window"], 272_000);
        assert_eq!(lead["stravia"]["max_output_tokens"], 272_000);

        let kimi = listed
            .iter()
            .find(|row| row["id"] == "kimi-single")
            .expect("kimi-single");
        assert_eq!(kimi["stravia"]["context_window"], 262_000);
        assert_eq!(kimi["stravia"]["max_output_tokens"], 262_000);
    }
}
