use crate::GatewayAdminExt;
use serde_json::json;

use super::*;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};
use stravia_core::provider_models::{
    CreateManualProviderModel, ProviderModelSelectionPolicy, UpdateProviderModelSelection,
};
use stravia_core::thinking::mapping_control;

#[test]
fn route_conflict_requires_the_exact_requested_id() {
    let conflict = || anyhow::anyhow!("Route ID already exists: route-a");
    let error = route_write_error(conflict(), "route-a");
    let public = error.downcast_ref::<crate::AdminError>().unwrap();
    assert_eq!(public.kind, AdminErrorKind::Conflict);
    assert_eq!(public.code, Some("ROUTE_ID_CONFLICT"));
    assert_eq!(public.params, json!({"route_id":"route-a"}));
    assert!(!route_write_error(conflict(), "route-b").is::<crate::AdminError>());
}

async fn route_fixture_with_protocol(
    protocol: &str,
) -> anyhow::Result<(tempfile::TempDir, Gateway, Provider)> {
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        },
        std::sync::Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await?;
    let provider = create_route_provider(&gateway.admin(), "Route Test Provider", protocol).await?;
    Ok((data_dir, gateway, provider))
}

fn route_provider_input(name: &str, protocol: &str) -> CreateProvider {
    CreateProvider {
        name: Some(name.into()),
        source: ProviderSourceInput::Custom {
            vendor: "custom".into(),
            channel: "default".into(),
            protocol: Some(protocol.into()),
            base_url: "http://127.0.0.1:9".into(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: Default::default(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    }
}

async fn create_route_provider(
    admin: &AdminService,
    name: &str,
    protocol: &str,
) -> anyhow::Result<Provider> {
    let provider = admin
        .create_provider(route_provider_input(name, protocol))
        .await?;
    admin
        .create_manual_provider_model(
            &provider.id,
            "upstream-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "upstream-model",
                    "name": "Upstream Model",
                    "limit": {
                        "context": 200000,
                        "output": 32000
                    },
                    "modalities": {
                        "input": ["text", "image"],
                        "output": ["text"]
                    }
                }),
            },
        )
        .await?;
    Ok(provider)
}

async fn route_fixture() -> anyhow::Result<(tempfile::TempDir, Gateway, Provider)> {
    route_fixture_with_protocol("openai-compatible").await
}

#[tokio::test]
async fn remote_compaction_requires_a_native_protocol() -> anyhow::Result<()> {
    for (protocol, expected) in [
        ("open-responses", true),
        ("anthropic-messages", false),
        ("openai-compatible", false),
    ] {
        let (_dir, gateway, provider) = route_fixture_with_protocol(protocol).await?;
        let admin = gateway.admin();
        let route = admin
            .create_model(modality_route_input(
                "compact-route",
                &provider.id,
                stravia_core::db::models::RoutePurpose::Inference,
                &[("upstream-model", true)],
            ))
            .await?;
        assert_eq!(
            serde_json::to_value(&route)?["supports_remote_compaction"],
            json!(expected),
            "protocol {protocol}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn remote_compaction_requires_every_configured_target() -> anyhow::Result<()> {
    let (_dir, gateway, provider) = route_fixture_with_protocol("open-responses").await?;
    let admin = gateway.admin();
    let mut targets =
        vec![json!({"backend_kind":"provider","provider_id":provider.id,"model":"upstream-model"})];
    for (protocol, native) in [("open-responses", true), ("anthropic-messages", false)] {
        let other = admin
            .create_provider(CreateProvider {
                name: Some(protocol.into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some(protocol.into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        register_output_model(&admin, &other.id, "upstream-model", json!({
            "limit":{"context":if native {128000} else {256000}, "output": if native {None} else {Some(128000)}},
            "modalities":{"input":if native {vec!["text","image"]} else {vec!["text"]},"output":["text"]}
        })).await?;
        targets.push(json!({"backend_kind":"provider","provider_id":other.id,"model":"upstream-model","enabled":native}));
    }
    let eligible = admin
        .create_model(serde_json::from_value(json!({
            "model_id":"compact-route", "purpose":"inference", "targets":&targets[..2]
        }))?)
        .await?;
    assert!(eligible.supports_remote_compaction);

    let mixed = admin
        .update_model(
            "compact-route",
            serde_json::from_value(json!({
                "targets":targets
            }))?,
        )
        .await?;
    assert!(
        !mixed.supports_remote_compaction,
        "disabled unsupported Target must still veto the flag"
    );
    assert_eq!(mixed.context_window, Some(128000));
    assert_eq!(mixed.max_output_tokens, Some(32000));
    let mut all_enabled = mixed.clone();
    all_enabled.targets[2].enabled = true;
    RouteModule::new(&gateway)
        .refresh_route_target_projections(std::slice::from_mut(&mut all_enabled))
        .await?;
    assert_eq!(all_enabled.max_output_tokens, Some(128000));
    assert!(mixed.supports_image_input);
    let mut catalog = [eligible.clone(), mixed.clone()];
    for model in &mut catalog {
        model.supports_remote_compaction = !model.supports_remote_compaction;
        model.context_window = None;
        model.max_output_tokens = None;
    }
    RouteModule::new(&gateway)
        .project_public_catalog(&mut catalog)
        .await?;
    assert!(catalog[0].supports_remote_compaction);
    assert!(!catalog[1].supports_remote_compaction);
    assert_eq!(catalog[1].context_window, Some(128000));
    assert_eq!(catalog[1].max_output_tokens, Some(32000));
    let listed = serde_json::to_value(admin.list_models().await?)?;
    assert_eq!(listed[0]["supports_remote_compaction"], json!(false));

    let detail = admin
        .get_provider_model(&provider.id, "upstream-model")
        .await?;
    admin
        .update_provider_model_selection(
            &provider.id,
            "upstream-model",
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceDisabled,
                revision: detail.revision,
            },
        )
        .await?;
    let mut historical = eligible.clone();
    let projection = RouteModule::new(&gateway);
    projection
        .refresh_route_target_projections(std::slice::from_mut(&mut historical))
        .await?;
    assert!(
        !historical.supports_remote_compaction,
        "unavailable model is not eligible"
    );
    historical = eligible.clone();
    historical.targets[0].destination = stravia_core::db::identity::TargetDestination::new(
        provider.id.into(),
        "missing-model".into(),
    );
    projection
        .refresh_route_target_projections(std::slice::from_mut(&mut historical))
        .await?;
    assert!(
        !historical.supports_remote_compaction,
        "missing model evidence is not support"
    );
    historical = eligible;
    historical.targets.clear();
    projection
        .refresh_route_target_projections(std::slice::from_mut(&mut historical))
        .await?;
    assert!(
        !historical.supports_remote_compaction,
        "empty Target set is not support"
    );
    Ok(())
}

fn modality_route_input(
    route_id: &str,
    provider_id: &str,
    modality: stravia_core::db::models::RoutePurpose,
    models: &[(&str, bool)],
) -> CreateRoute {
    serde_json::from_value(json!({
        "model_id": route_id,
        "purpose": modality,
        "targets": models.iter().map(|(model, enabled)| json!({
            "backend_kind": "provider", "provider_id": provider_id, "model": model, "enabled": enabled
        })).collect::<Vec<_>>()
    }))
    .expect("valid Route test input")
}

async fn register_output_model(
    admin: &AdminService,
    provider_id: &str,
    model_id: &str,
    metadata: serde_json::Value,
) -> anyhow::Result<()> {
    admin
        .create_manual_provider_model(
            provider_id,
            model_id,
            CreateManualProviderModel {
                template_id: None,
                metadata,
            },
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn route_candidates_and_writes_use_registered_outputs_not_read_fallbacks()
-> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::{ImageGeneration, Inference};
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for (id, metadata, expected) in [
        (
            "text",
            json!({"modalities":{"input":["image"],"output":["text"]}}),
            vec![Inference],
        ),
        (
            "image",
            json!({"modalities":{"input":["text"],"output":["image"]}}),
            vec![ImageGeneration],
        ),
        (
            "dual",
            json!({"modalities":{"input":["text"],"output":["text","image"]}}),
            vec![Inference, ImageGeneration],
        ),
        ("missing", json!({}), vec![]),
        ("null-modalities", json!({"modalities":null}), vec![]),
        (
            "missing-output",
            json!({"modalities":{"input":["text"]}}),
            vec![],
        ),
        (
            "empty",
            json!({"modalities":{"input":[],"output":[]}}),
            vec![],
        ),
        (
            "audio",
            json!({"modalities":{"input":["text"],"output":["audio"]}}),
            vec![],
        ),
    ] {
        register_output_model(&admin, &provider.id, id, metadata).await?;
        let detail = admin.get_provider_model(&provider.id, id).await?;
        assert_eq!(detail.route_purposes, expected, "{id}");
        let summary = admin
            .list_provider_models(&provider.id)
            .await?
            .models
            .into_iter()
            .find(|model| model.id == id)
            .expect("registered model");
        assert_eq!(summary.route_purposes, expected, "{id}");
        if id == "missing" {
            assert!(detail.metadata.modalities.is_none());
        }
        for modality in [Inference, ImageGeneration] {
            let result = admin
                .create_model(modality_route_input(
                    &format!("{id}-{}", modality.as_str()),
                    &provider.id,
                    modality,
                    &[(id, true)],
                ))
                .await;
            if expected.contains(&modality) {
                assert_eq!(result?.purpose, Some(modality));
            } else {
                assert!(
                    result
                        .expect_err("unregistered output cannot bind")
                        .to_string()
                        .contains("ROUTE_PURPOSE_MISMATCH"),
                    "{id}"
                );
            }
        }
    }
    let prepared = admin
        .prepare_provider_model(&provider.id, "prepared", None)
        .await?;
    register_output_model(
        &admin,
        &provider.id,
        "prepared",
        prepared.metadata.to_value()?,
    )
    .await?;
    let error = admin
        .create_model(modality_route_input(
            "prepared",
            &provider.id,
            Inference,
            &[("prepared", true)],
        ))
        .await
        .expect_err("preparing a model must not authorize inference");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    let detail = admin.get_provider_model(&provider.id, "missing").await?;
    admin
        .update_provider_model_selection(
            &provider.id,
            "missing",
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceEnabled,
                revision: detail.revision,
            },
        )
        .await?;
    assert!(
        admin
            .get_provider_model(&provider.id, "missing")
            .await?
            .route_purposes
            .is_empty()
    );
    let error = admin
        .create_model(modality_route_input(
            "forced-unknown",
            &provider.id,
            Inference,
            &[("missing", true)],
        ))
        .await
        .expect_err("ForceEnabled cannot invent an output declaration");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    Ok(())
}

#[tokio::test]
async fn route_modality_switch_validates_disabled_targets_and_is_atomic() -> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::{ImageGeneration, Inference};
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for (id, outputs) in [
        ("image", json!(["image"])),
        ("dual", json!(["text", "image"])),
    ] {
        register_output_model(
            &admin,
            &provider.id,
            id,
            json!({"modalities":{"output":outputs}}),
        )
        .await?;
    }
    let original = admin
        .create_model(modality_route_input(
            "switch",
            &provider.id,
            Inference,
            &[("dual", true), ("upstream-model", false)],
        ))
        .await?;
    let error = admin
        .update_model(
            "switch",
            UpdateRoute {
                purpose: Some(ImageGeneration),
                ..Default::default()
            },
        )
        .await
        .expect_err("disabled incompatible Target must block switch");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    let unchanged = admin.get_model("switch").await?;
    assert_eq!(
        serde_json::to_value(&unchanged)?,
        serde_json::to_value(&original)?
    );
    let retained_dual_id = original
        .targets
        .iter()
        .find(|target| target.model().is_some_and(|m| m.as_str() == "dual"))
        .expect("dual Target")
        .id
        .clone();
    let replacement = modality_route_input(
        "switch",
        &provider.id,
        ImageGeneration,
        &[("dual", true), ("image", false)],
    );
    let switched = admin
        .update_model(
            "switch",
            UpdateRoute {
                purpose: Some(ImageGeneration),
                targets: Some(replacement.targets),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(switched.id, original.id);
    assert_eq!(switched.purpose, Some(ImageGeneration));
    assert_eq!(
        switched
            .targets
            .iter()
            .find(|target| target.model().is_some_and(|m| m.as_str() == "dual"))
            .expect("retained dual Target")
            .id,
        retained_dual_id
    );
    Ok(())
}

#[tokio::test]
async fn copy_provider_targets_resolves_aliases_and_rejects_partial_inventory() -> anyhow::Result<()>
{
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    let request_id = uuid::Uuid::new_v4();
    let connect = || {
        admin.connect_provider_copy(
            &source.id,
            request_id,
            true,
            route_provider_input("New account", &source.protocol),
            None,
        )
    };
    for id in ["zhipuai/glm-4.6", "blocked"] {
        register_output_model(
            &admin,
            &source.id,
            id,
            json!({"operations":["image_generation"], "modalities":{"output":["image"]}}),
        )
        .await?;
    }
    admin
        .create_model(modality_route_input(
            "images",
            &source.id,
            RoutePurpose::ImageGeneration,
            &[("GLM-4.6", true), ("blocked", true)],
        ))
        .await?;
    let blocked = admin.get_provider_model(&source.id, "blocked").await?;
    let change = async |policy, revision| {
        admin
            .update_provider_model_selection(
                &source.id,
                "blocked",
                UpdateProviderModelSelection { policy, revision },
            )
            .await
    };
    change(
        ProviderModelSelectionPolicy::ForceDisabled,
        blocked.revision,
    )
    .await?;
    let error = connect().await.unwrap_err();
    assert!(
        error.to_string().contains("PROVIDER_MODEL_UNAVAILABLE"),
        "{error}"
    );
    assert_eq!(admin.list_providers().await?.len(), 1);
    assert_eq!(admin.get_model("images").await?.targets.len(), 2);
    let blocked = admin.get_provider_model(&source.id, "blocked").await?;
    change(ProviderModelSelectionPolicy::Auto, blocked.revision).await?;
    let (destination, published) = connect().await?;
    assert!(published);
    assert_eq!(connect().await?.0.id, destination.id);
    let route = admin.get_model("images").await?;
    assert_eq!(route.targets.len(), 4);
    assert!(route.targets.iter().any(|target| {
        target
            .provider_id()
            .is_some_and(|id| id.as_str() == destination.id)
            && target.model().unwrap().as_str() == "zhipuai/glm-4.6"
    }));
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&destination.id, "GLM-4.6")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn copy_provider_targets_does_not_collapse_exact_namespaces() -> anyhow::Result<()> {
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    let request_id = uuid::Uuid::new_v4();
    let connect = || {
        admin.connect_provider_copy(
            &source.id,
            request_id,
            true,
            route_provider_input("New account", &source.protocol),
            None,
        )
    };
    for id in ["a/model", "b/model"] {
        register_output_model(
            &admin,
            &source.id,
            id,
            json!({"modalities":{"output":["text"]}}),
        )
        .await?;
    }
    admin
        .create_model(modality_route_input(
            "namespaced",
            &source.id,
            RoutePurpose::Inference,
            &[("a/model", true), ("b/model", true)],
        ))
        .await?;
    let (destination, published) = connect().await?;
    assert!(published);
    assert_eq!(connect().await?.0.id, destination.id);
    let route = admin.get_model("namespaced").await?;
    let mut models = route
        .targets
        .iter()
        .filter(|target| {
            target
                .provider_id()
                .is_some_and(|id| id.as_str() == destination.id)
        })
        .map(|t| t.model_str())
        .collect::<Vec<_>>();
    models.sort_unstable();
    assert_eq!(models, ["a/model", "b/model"]);
    Ok(())
}

#[tokio::test]
async fn copy_provider_targets_disabled_sibling_and_exact_unbind() -> anyhow::Result<()> {
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    let dest = create_route_provider(&admin, "Sibling", &source.protocol).await?;
    for provider in [&source, &dest] {
        for model in ["a/model", "b/model"] {
            register_output_model(
                &admin,
                &provider.id,
                model,
                json!({"modalities":{"output":["text"]}}),
            )
            .await?;
        }
    }
    let mut route = modality_route_input(
        "siblings",
        &source.id,
        RoutePurpose::Inference,
        &[("a/model", true), ("b/model", true)],
    );
    route.targets[1].provider_id = dest.id.clone();
    admin.create_model(route).await?;
    let set = async |policy| {
        let model = admin.get_provider_model(&dest.id, "a/model").await?;
        admin
            .update_provider_model_selection(
                &dest.id,
                "a/model",
                UpdateProviderModelSelection {
                    policy,
                    revision: model.revision,
                },
            )
            .await
    };
    set(ProviderModelSelectionPolicy::ForceDisabled).await?;
    let bind = || {
        admin.bind_route(serde_json::from_value(json!({"backend_kind":"provider","route_id":"siblings","provider_id":dest.id,"model":"a/model"})).unwrap())
    };
    let error = bind().await.unwrap_err();
    assert!(
        error.to_string().contains("PROVIDER_MODEL_UNAVAILABLE"),
        "{error}"
    );
    set(ProviderModelSelectionPolicy::Auto).await?;
    bind().await?;
    let remaining = RouteModule::new(&gateway)
        .unbind(RouteUnbind {
            route_id: "siblings".into(),
            target: RouteUnbindTarget::Provider {
                provider_id: dest.id.clone(),
                model: "a/model".into(),
            },
        })
        .await?
        .unwrap();
    assert_eq!(remaining.targets.len(), 2);
    assert!(remaining.targets.iter().any(|target| {
        target.provider_id().is_some_and(|p| p.as_str() == dest.id)
            && target.model_str() == "b/model"
    }));
    Ok(())
}

#[tokio::test]
async fn copy_provider_targets_rejects_missing_namespace_and_preserves_only_target()
-> anyhow::Result<()> {
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    register_output_model(
        &admin,
        &source.id,
        "b/model",
        json!({"modalities":{"output":["text"]}}),
    )
    .await?;
    admin
        .create_model(modality_route_input(
            "only-b",
            &source.id,
            RoutePurpose::Inference,
            &[("b/model", true)],
        ))
        .await?;
    let remaining = admin
        .unbind_route(UnbindRouteInput::Provider {
            route_id: "only-b".into(),
            provider_id: source.id.clone(),
            model: "a/model".into(),
        })
        .await?
        .unwrap();
    assert_eq!(remaining.targets[0].model_str(), "b/model");
    assert!(admin.bind_route(serde_json::from_value(json!({"backend_kind":"provider","provider_id":source.id,"route_id":"only-b","model":"a/model"}))?).await.is_err());
    let mut legacy = remaining
        .targets
        .iter()
        .map(CreateTarget::from_target_config)
        .collect::<Vec<_>>();
    legacy[0].model = "a/model".into();
    let record = RouteModule::new(&gateway).update_record(
        remaining,
        UpdateRoute {
            targets: Some(legacy),
            ..Default::default()
        },
    )?;
    gateway.storage.routes().put(record).await?;
    let error = admin
        .connect_provider_copy(
            &source.id,
            uuid::Uuid::new_v4(),
            true,
            route_provider_input("Missing", &source.protocol),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("PROVIDER_MODEL_NOT_FOUND"),
        "{error}"
    );
    assert_eq!(admin.list_providers().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn connected_copy_and_deletion_take_routes_before_vendor_configuration() -> anyhow::Result<()>
{
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    let vendor = gateway.vendor_plugins.configuration_guard("custom").await;
    let copy = admin.connect_provider_copy(
        &source.id,
        uuid::Uuid::new_v4(),
        true,
        route_provider_input("Race", &source.protocol),
        None,
    );
    tokio::pin!(copy);
    let delete = admin.delete_provider(&source.id);
    tokio::pin!(delete);
    // 复制必须在等待配置锁时已经持有路由锁，此时删除排队而不能反向抢占。
    let (saved, deleted) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        std::future::poll_fn(|cx| {
            use std::future::Future;
            assert!(copy.as_mut().poll(cx).is_pending());
            if gateway.route_media_mutation.try_lock().is_err() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        assert!(futures::poll!(&mut delete).is_pending());
        drop(vendor);
        tokio::join!(copy, delete)
    })
    .await?;
    let (saved, published) = saved?;
    assert!(published);
    deleted?;
    assert_eq!(admin.list_providers().await?[0].id, saved.id);
    Ok(())
}

#[tokio::test]
async fn connected_copy_is_atomic_and_republish_does_not_copy_new_targets() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        },
        std::sync::Arc::new(stravia_core::storage::SqliteStorage::from_pool(
            pool.clone(),
        )),
    )
    .await?;
    let admin = gateway.admin();
    let source = create_route_provider(&admin, "Original", "openai-compatible").await?;
    let route = |name: &str| {
        modality_route_input(
            name,
            &source.id,
            RoutePurpose::Inference,
            &[("upstream-model", true)],
        )
    };
    admin.create_model(route("before")).await?;
    let request_id = uuid::Uuid::new_v4();
    let connect = || {
        admin.connect_provider_copy(
            &source.id,
            request_id,
            true,
            route_provider_input("Atomic", &source.protocol),
            None,
        )
    };
    let set = async |policy| {
        let model = admin
            .get_provider_model(&source.id, "upstream-model")
            .await?;
        admin
            .update_provider_model_selection(
                &source.id,
                "upstream-model",
                UpdateProviderModelSelection {
                    policy,
                    revision: model.revision,
                },
            )
            .await
    };
    // 预留后等待配置锁期间取消，不得把操作号留给一个不存在的连接。
    let vendor = gateway.vendor_plugins.configuration_guard("custom").await;
    {
        let pending = connect();
        tokio::pin!(pending);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            std::future::poll_fn(|cx| {
                use std::future::Future;
                assert!(pending.as_mut().poll(cx).is_pending());
                if gateway.route_media_mutation.try_lock().is_err() {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }),
        )
        .await?;
    }
    drop(vendor);
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE providers RENAME TO unavailable_providers")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(crate::is_storage_error(&connect().await.unwrap_err()));
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE unavailable_providers RENAME TO providers")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    set(ProviderModelSelectionPolicy::ForceDisabled).await?;
    assert!(
        connect()
            .await
            .unwrap_err()
            .to_string()
            .contains("PROVIDER_MODEL_UNAVAILABLE")
    );
    assert_eq!(admin.list_providers().await?.len(), 1);
    assert_eq!(admin.get_model("before").await?.targets.len(), 1);
    set(ProviderModelSelectionPolicy::Auto).await?;
    // 丢弃 HTTP 调用后不再重提，完成屏障是提交任务释放路由锁。
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    crate::runtime::runtime_state_from_gateway(&gateway, |state| {
        state.copies.lock().lose_ack = Some((entered, paused))
    });
    let committed = {
        let pending = connect();
        tokio::pin!(pending);
        tokio::select! {
            result=&mut pending=>panic!("unexpected early response: {}",result.is_ok()),
            id=tokio::time::timeout(std::time::Duration::from_secs(10),observed)=>id??,
        }
    };
    release.send(()).unwrap();
    drop(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            gateway.route_media_mutation.lock(),
        )
        .await?,
    );
    assert!(
        gateway
            .model_cache
            .load()
            .models()
            .iter()
            .any(|route| route.model_id == "before"
                && route.targets.iter().any(|target| target
                    .provider_id()
                    .is_some_and(|id| id.as_str() == committed)))
    );
    assert_eq!(
        committed,
        admin.provider_copy_status(&source.id, request_id).await?.id
    );
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE model_backends RENAME TO temporarily_unavailable")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let failed = admin.publish_provider_bindings().await.unwrap_err();
    assert!(failed.to_string().contains("BATCH_BIND_REFRESH_FAILED"));
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE temporarily_unavailable RENAME TO model_backends")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let late = RouteModule::new(&gateway)
        .prepare_create(route("after"))
        .await?;
    gateway.storage.routes().put(late).await?;
    assert!(
        !gateway
            .model_cache
            .load()
            .models()
            .iter()
            .any(|r| r.model_id == "after")
    );
    admin.publish_provider_bindings().await?;
    assert!(
        gateway
            .model_cache
            .load()
            .models()
            .iter()
            .any(|r| r.model_id == "after" && r.targets.len() == 1)
    );
    assert_eq!(admin.get_model("before").await?.targets.len(), 2);
    assert_eq!(admin.get_model("after").await?.targets.len(), 1);
    Ok(())
}

#[tokio::test]
async fn copy_provider_targets_requires_distinct_compatible_connections() -> anyhow::Result<()> {
    let (_dir, gateway, source) = route_fixture().await?;
    let admin = gateway.admin();
    assert!(
        admin
            .ensure_copy_source(&source.id, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("same provider")
    );
    for (vendor, channel, protocol) in [
        ("custom", "default", "open-responses"),
        ("custom", "other", "openai-compatible"),
        ("openai", "default", "openai-compatible"),
    ] {
        let destination = gateway
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: format!("{vendor}-{channel}-{protocol}"),
                vendor: Some(vendor.into()),
                channel: Some(channel.into()),
                protocol: protocol.into(),
                base_url: source.base_url.clone(),
                preset_key: None,
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: source.auth_mode.clone(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        assert!(
            admin
                .ensure_copy_source(&source.id, &destination)
                .await
                .unwrap_err()
                .to_string()
                .contains("must match")
        );
    }
    Ok(())
}

#[tokio::test]
async fn new_target_with_same_model_suffix_must_match_route_output() -> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::Inference;
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for (model, outputs) in [("a/model", json!(["text"])), ("b/model", json!(["image"]))] {
        register_output_model(
            &admin,
            &provider.id,
            model,
            json!({"modalities":{"output":outputs}}),
        )
        .await?;
    }
    let original = admin
        .create_model(modality_route_input(
            "same-suffix",
            &provider.id,
            Inference,
            &[("a/model", true)],
        ))
        .await?;
    let mut proposed = route_targets_for_update(&original);
    proposed.extend(
        modality_route_input("unused", &provider.id, Inference, &[("b/model", true)]).targets,
    );
    let error = admin
        .update_model(
            "same-suffix",
            UpdateRoute {
                targets: Some(proposed),
                ..Default::default()
            },
        )
        .await
        .expect_err("a distinct registered model must not inherit a retained Target exemption");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    let persisted = admin.get_model("same-suffix").await?;
    assert_eq!(persisted.purpose, Some(Inference));
    assert_eq!(persisted.targets.len(), 1);
    assert_eq!(persisted.targets[0].id, original.targets[0].id);
    assert_eq!(
        persisted.targets[0].provider_id(),
        original.targets[0].provider_id()
    );
    assert_eq!(persisted.targets[0].model().unwrap().as_str(), "a/model");
    assert!(persisted.targets[0].enabled);
    Ok(())
}

#[tokio::test]
async fn unchanged_mismatch_is_retained_but_new_disabled_mismatch_is_rejected() -> anyhow::Result<()>
{
    use stravia_core::db::models::RoutePurpose::Inference;
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let route = admin
        .create_model(modality_route_input(
            "drift",
            &provider.id,
            Inference,
            &[("upstream-model", true)],
        ))
        .await?;
    let detail = admin
        .get_provider_model(&provider.id, "upstream-model")
        .await?;
    admin
        .update_provider_model(
            &provider.id,
            "upstream-model",
            stravia_core::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([
                    ("modalities.input".to_string(), json!(["text"])),
                    ("modalities.output".to_string(), json!(["image"])),
                ]),
            },
        )
        .await?;
    let drifted = admin.get_model("drift").await?;
    assert_eq!(drifted.targets[0].id, route.targets[0].id);
    assert!(drifted.targets[0].purpose_mismatch);
    let saved = admin
        .update_model(
            "drift",
            UpdateRoute {
                targets: Some(route_targets_for_update(&drifted)),
                ..Default::default()
            },
        )
        .await?;
    assert!(saved.targets[0].purpose_mismatch);
    register_output_model(
        &admin,
        &provider.id,
        "image",
        json!({"modalities":{"output":["image"]}}),
    )
    .await?;
    let mut proposed = route_targets_for_update(&saved);
    proposed.extend(
        modality_route_input("unused", &provider.id, Inference, &[("image", false)]).targets,
    );
    let error = admin
        .update_model(
            "drift",
            UpdateRoute {
                targets: Some(proposed),
                ..Default::default()
            },
        )
        .await
        .expect_err("new disabled Target must still match");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    assert_eq!(admin.get_model("drift").await?.targets.len(), 1);
    let detail = admin
        .get_provider_model(&provider.id, "upstream-model")
        .await?;
    admin
        .update_provider_model(
            &provider.id,
            "upstream-model",
            stravia_core::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([(
                    "modalities.output".to_string(),
                    json!(["text"]),
                )]),
            },
        )
        .await?;
    let repaired = admin.get_model("drift").await?;
    assert_eq!(repaired.targets[0].id, route.targets[0].id);
    assert!(!repaired.targets[0].purpose_mismatch);
    Ok(())
}

#[tokio::test]
async fn one_click_modality_selection_and_duplicate_binding_revalidate_outputs()
-> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::{ImageGeneration, Inference};
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let missing_route = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("not-created".into()),
            purpose: None,
            provider_id: provider.id.clone(),
            model: "upstream-model".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("explicit binding cannot implicitly create a Route modality");
    assert!(missing_route.to_string().contains("ROUTE_NOT_FOUND"));
    for (id, outputs, expected) in [
        ("text", json!(["text"]), Some(Inference)),
        ("dual", json!(["image", "text"]), Some(Inference)),
        ("image", json!(["image"]), Some(ImageGeneration)),
        ("audio", json!(["audio"]), None),
    ] {
        register_output_model(
            &admin,
            &provider.id,
            id,
            json!({"modalities":{"output":outputs}}),
        )
        .await?;
        let result = admin
            .bind_route(BindRouteInput::Provider {
                route_id: None,
                purpose: None,
                provider_id: provider.id.clone(),
                model: id.into(),
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await;
        if let Some(expected) = expected {
            assert_eq!(result?.purpose, Some(expected));
        } else {
            assert!(
                result
                    .expect_err("unsupported output must not connect")
                    .to_string()
                    .contains("ROUTE_PURPOSE_UNREGISTERED")
            );
        }
    }
    let detail = admin.get_provider_model(&provider.id, "text").await?;
    admin
        .update_provider_model(
            &provider.id,
            "text",
            stravia_core::provider_models::UpdateProviderModel {
                revision: detail.revision,
                changes: std::collections::BTreeMap::from([(
                    "modalities.output".to_string(),
                    json!(["image"]),
                )]),
            },
        )
        .await?;
    let error = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: None,
            provider_id: provider.id.clone(),
            model: "text".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("duplicate binding cannot bypass output drift");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    assert_eq!(admin.get_model("text").await?.purpose, Some(Inference));
    let connected = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("image".into()),
            purpose: None,
            provider_id: provider.id.clone(),
            model: "dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(connected.purpose, Some(ImageGeneration));
    let error = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("image".into()),
            purpose: None,
            provider_id: provider.id.clone(),
            model: "upstream-model".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("explicit bind must obey existing image route modality");
    assert!(error.to_string().contains("ROUTE_PURPOSE_MISMATCH"));
    assert_eq!(admin.get_model("image").await?.targets.len(), 2);
    assert!(
        admin
            .list_models()
            .await?
            .iter()
            .all(|route| route.model_id.as_str() != "audio")
    );
    Ok(())
}

#[tokio::test]
async fn unconfigured_route_rejects_new_same_suffix_target_but_retains_legacy_alias()
-> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::Inference;
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for model in ["a/model", "b/model"] {
        register_output_model(
            &admin,
            &provider.id,
            model,
            json!({"modalities":{"output":["text"]}}),
        )
        .await?;
    }
    let original = gateway
        .storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: "unconfigured-same-suffix".into(),
            purpose: None,
            display_name: None,
            selection_strategy: "traffic_equalization".into(),
            is_enabled: true,
            targets: Some(
                modality_route_input("unused", &provider.id, Inference, &[("a/model", true)])
                    .targets,
            ),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let saved = admin
        .update_model(
            "unconfigured-same-suffix",
            UpdateRoute {
                display_name: Some(Some("Retained legacy Target".into())),
                targets: Some(route_targets_for_update(&original)),
                ..Default::default()
            },
        )
        .await?;
    assert!(saved.purpose.is_none());
    assert_eq!(saved.targets[0].id, original.targets[0].id);
    assert_eq!(saved.targets[0].model().unwrap().as_str(), "a/model");
    let mut proposed = route_targets_for_update(&saved);
    proposed.extend(
        modality_route_input("unused", &provider.id, Inference, &[("b/model", true)]).targets,
    );
    let error = admin
        .update_model(
            "unconfigured-same-suffix",
            UpdateRoute {
                targets: Some(proposed),
                ..Default::default()
            },
        )
        .await
        .expect_err("a distinct same-suffix Target requires an explicit Route modality");
    assert!(error.to_string().contains("ROUTE_PURPOSE_UNCONFIGURED"));
    let persisted = admin.get_model("unconfigured-same-suffix").await?;
    assert!(persisted.purpose.is_none());
    assert_eq!(persisted.targets.len(), 1);
    assert_eq!(persisted.targets[0].id, original.targets[0].id);
    assert_eq!(persisted.targets[0].model().unwrap().as_str(), "a/model");
    Ok(())
}

#[tokio::test]
async fn historical_route_requires_explicit_modality_and_generation_does_not_bind_it()
-> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::{ImageGeneration, Inference};
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    register_output_model(
        &admin,
        &provider.id,
        "dual",
        json!({"modalities":{"output":["text","image"]}}),
    )
    .await?;
    let route = gateway
        .storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: "historical".into(),
            purpose: None,
            display_name: Some("Legacy".into()),
            selection_strategy: "traffic_equalization".into(),
            is_enabled: false,
            targets: Some(
                modality_route_input("unused", &provider.id, Inference, &[("dual", true)]).targets,
            ),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    for update in [
        UpdateRoute {
            is_enabled: Some(true),
            ..Default::default()
        },
        UpdateRoute {
            display_name: Some(Some("Still historical".into())),
            ..Default::default()
        },
    ] {
        assert!(
            admin
                .update_model("historical", update)
                .await?
                .purpose
                .is_none()
        );
    }
    let error = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("historical".into()),
            purpose: None,
            provider_id: provider.id.clone(),
            model: "dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("historical duplicate binding cannot recover route");
    assert!(error.to_string().contains("ROUTE_PURPOSE_UNCONFIGURED"));
    let recovered = admin
        .update_model(
            "historical",
            UpdateRoute {
                purpose: Some(ImageGeneration),
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(recovered.id, route.id);
    assert!(!recovered.is_enabled);
    assert_eq!(recovered.targets[0].id, route.targets[0].id);
    admin
        .update_media_generation_config(stravia_core::media_generation::MediaGenerationConfig {
            image: stravia_core::media_generation::ImageGenerationConfig { enabled: false },
            speech: Default::default(),
        })
        .await?;
    let switched = admin
        .update_model(
            "historical",
            UpdateRoute {
                purpose: Some(Inference),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(switched.purpose, Some(Inference));
    Ok(())
}

#[tokio::test]
async fn missing_model_modalities_remain_undeclared_without_overriding_declarations()
-> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let prepared = admin
        .prepare_provider_model(&provider.id, "metadata-free-model", None)
        .await?;
    assert_eq!(
        prepared.snapshot_state,
        stravia_core::provider_models::SnapshotState::Unregistered
    );
    assert!(prepared.metadata.modalities.is_none());
    assert!(prepared.metadata.operations.is_empty());
    assert!(prepared.metadata.limit.is_none());
    assert!(prepared.metadata.reasoning_efforts.is_none());

    for (id, metadata, expected) in [
        ("metadata-free-model", json!({}), Value::Null),
        (
            "null-modalities-model",
            json!({"modalities": null}),
            Value::Null,
        ),
        (
            "audio-model",
            json!({"modalities": {"input": ["audio"], "output": ["audio"]}}),
            json!({"input": ["audio"], "output": ["audio"]}),
        ),
        (
            "empty-modalities-model",
            json!({"modalities": {"input": [], "output": []}}),
            json!({"input": [], "output": []}),
        ),
    ] {
        admin
            .create_manual_provider_model(
                &provider.id,
                id,
                CreateManualProviderModel {
                    template_id: None,
                    metadata,
                },
            )
            .await?;
        let detail = admin.get_provider_model(&provider.id, id).await?;
        assert_eq!(detail.metadata.to_value()?["modalities"], expected);
        let summary = admin
            .list_provider_models(&provider.id)
            .await?
            .models
            .into_iter()
            .find(|model| model.id == id)
            .expect("saved model");
        assert_eq!(
            serde_json::to_value(summary.specification)?["modalities"],
            expected
        );
        let capabilities = admin.get_model_capabilities(&provider.id, id).await?;
        assert_eq!(
            json!(capabilities.input_modalities),
            expected.get("input").cloned().unwrap_or(json!([]))
        );
        assert_eq!(
            json!(capabilities.output_modalities),
            expected.get("output").cloned().unwrap_or(json!([]))
        );
    }
    Ok(())
}

#[tokio::test]
async fn provider_operations_pin_replace_restore_and_fail_closed() -> anyhow::Result<()> {
    use stravia_core::provider_models::{
        ModelOperation, NewProviderModelRecord, ProviderModelField, ProviderModelMetadata,
        ProviderModelPresence, ProviderModelSourceKind, RestoreProviderModelSync, SnapshotState,
        SourceStamp, UpdateProviderModel,
    };
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let id = "declared-zy";
    let metadata = ProviderModelMetadata::from_discovery(
        id,
        Some(json!({"operations":["infer"], "features":["new-tag"]})),
        json!({"operations":["image_generation"], "modalities":{"input":[]}}),
    )?;
    gateway
        .storage
        .provider_models()
        .create(
            NewProviderModelRecord {
                provider_id: provider.id.clone(),
                model_id: id.into(),
                source_kind: ProviderModelSourceKind::Discovered,
                snapshot_state: SnapshotState::Imported {
                    source: SourceStamp::Discovery,
                    pinned: Default::default(),
                },
                source_metadata: Some(metadata.clone()),
                metadata_source_provider_id: None,
                presence: ProviderModelPresence::Present,
                selection_policy: ProviderModelSelectionPolicy::Auto,
                metadata,
            },
            None,
        )
        .await?;
    let detail = admin.get_provider_model(&provider.id, id).await?;
    let update = |revision, operations| UpdateProviderModel {
        revision,
        changes: BTreeMap::from([("operations".into(), operations)]),
    };
    assert!(
        admin
            .update_provider_model(
                &provider.id,
                id,
                update(detail.revision, json!(["embedding"]))
            )
            .await
            .is_err()
    );
    let pinned = admin
        .update_provider_model(&provider.id, id, update(detail.revision, json!([])))
        .await?;
    assert_eq!(pinned.pinned_fields, [ProviderModelField::Operations]);
    assert!(pinned.route_purposes.is_empty());
    assert_eq!(pinned.metadata.features, ["new-tag"]);
    assert_eq!(
        pinned.metadata.to_value()?["modalities"],
        json!({"input":[]})
    );
    let summary = admin
        .list_provider_models(&provider.id)
        .await?
        .models
        .into_iter()
        .find(|m| m.id == id)
        .unwrap();
    let spec = serde_json::to_value(summary.specification)?;
    assert_eq!(spec["schema_version"], 2);
    assert_eq!(spec["operations"], json!([]));
    assert_eq!(spec["features"], json!(["new-tag"]));
    assert_eq!(spec["modalities"], json!({"input":[]}));
    let err = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: None,
            provider_id: provider.id.clone(),
            model: id.into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("one-click must not invent a purpose");
    assert!(err.to_string().contains("ROUTE_PURPOSE_UNREGISTERED"));
    let updated = admin
        .update_provider_model(
            &provider.id,
            id,
            update(pinned.revision, json!(["audio_speech"])),
        )
        .await?;
    assert_eq!(updated.metadata.operations, [ModelOperation::AudioSpeech]);
    let restored = admin
        .restore_provider_model_sync(
            &provider.id,
            id,
            RestoreProviderModelSync {
                revision: updated.revision,
                fields: vec!["operations".into()],
            },
        )
        .await?;
    assert_eq!(
        restored.metadata.operations,
        [ModelOperation::ImageGeneration]
    );
    assert!(restored.pinned_fields.is_empty());
    Ok(())
}

#[test]
fn route_creation_requires_an_explicit_supported_purpose() {
    for modality in [
        None,
        Some(json!(null)),
        Some(json!("")),
        Some(json!("audio")),
        Some(json!("text")),
        Some(json!("image")),
    ] {
        let mut input = json!({
            "model_id": "client-model",
            "targets": [{"provider_id": "provider", "model": "upstream-model"}]
        });
        if let Some(modality) = modality {
            input["purpose"] = modality;
        }
        assert!(serde_json::from_value::<CreateRoute>(input).is_err());
    }
}

#[test]
fn route_purpose_updates_reject_null_and_unknown_without_defaulting() {
    let omitted = serde_json::from_value::<UpdateRoute>(json!({})).expect("ordinary patch");
    assert!(omitted.purpose.is_none());
    for value in [json!(null), json!(""), json!("audio")] {
        assert!(serde_json::from_value::<UpdateRoute>(json!({"purpose":value})).is_err());
    }
    assert_eq!(
        serde_json::from_value::<UpdateRoute>(json!({"purpose":"image_generation"}))
            .expect("explicit modality")
            .purpose,
        Some(stravia_core::db::models::RoutePurpose::ImageGeneration)
    );
}

#[test]
fn route_wire_inputs_require_targets_and_reject_legacy_fields() {
    let current = serde_json::from_value::<CreateRoute>(json!({
        "model_id": "client-model",
        "purpose": "inference",
        "display_name": "Friendly model",
        "targets": [{"backend_kind": "provider", "provider_id": "provider", "model": "upstream-model"}]
    }));
    assert!(current.is_ok());

    let missing_model = serde_json::from_value::<CreateRoute>(json!({
        "model_id": "research",
        "targets": [{"provider_id": "provider", "model": null}]
    }));
    assert!(missing_model.is_err());
    assert!(
        serde_json::from_value::<CreateRoute>(json!({
            "model_id": "research",
            "targets": [{"provider_id": "provider"}]
        }))
        .is_err()
    );

    for legacy in ["name", "target_provider", "target_model", "output_modality"] {
        let mut input = json!({"model_id": "client-model", "purpose": "inference", "targets": []});
        input[legacy] = json!("legacy");
        assert!(serde_json::from_value::<CreateRoute>(input).is_err());
        let mut update = json!({});
        update[legacy] = json!("legacy");
        assert!(serde_json::from_value::<UpdateRoute>(update).is_err());
    }
    assert!(
        serde_json::from_value::<UpdateRoute>(json!({
            "targets": [{"id": "caller-id", "provider_id": "provider", "model": "model"}]
        }))
        .is_err()
    );
}

#[test]
fn route_target_wire_input_rejects_removed_weight_and_missing_backend_kind() {
    let implicit_provider = serde_json::from_value::<CreateTarget>(json!({
        "provider_id": "provider",
        "model": "upstream-model"
    }));
    assert!(
        implicit_provider.is_err(),
        "implicit provider target without backend_kind must be rejected"
    );
    let target = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "provider",
        "provider_id": "provider",
        "model": "upstream-model",
        "weight": 100
    }));
    assert!(
        target.is_err(),
        "Target.weight must not remain in the write API"
    );
    assert!(
        serde_json::from_value::<CreateTarget>(json!({
            "backend_kind": "provider",
            "id": "caller-id", "provider_id": "provider", "model": "upstream-model"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<CreateTarget>(json!({
            "backend_kind": "provider",
            "provider_id": "provider",
            "model": "upstream-model",
            "max_queue_wait_ms": 5000
        }))
        .is_err()
    );
    let worker = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "worker",
        "worker_id": "worker-1",
        "engine_id": "audiocpp",
        "model": "kokoro",
        "max_queue_wait_ms": 5000
    }))
    .expect("valid discriminated worker target");
    assert_eq!(worker.worker_id.as_deref(), Some("worker-1"));
    assert_eq!(worker.worker_engine_id.as_deref(), Some("audiocpp"));
    assert_eq!(worker.max_queue_wait_ms, Some(5000));
}

#[test]
fn route_target_wire_input_defaults_enabled_and_accepts_disabled() {
    let enabled = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "provider",
        "provider_id": "provider",
        "model": "upstream-model"
    }))
    .expect("Target without enabled");
    let disabled = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "provider",
        "provider_id": "provider",
        "model": "standby-model",
        "enabled": false
    }))
    .expect("disabled Target");

    let missing_model = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "provider",
        "provider_id": "research-provider",
        "model": null
    }));
    let blank = serde_json::from_value::<CreateTarget>(json!({
        "backend_kind": "provider",
        "provider_id": "provider",
        "model": "   "
    }))
    .expect("structurally valid blank Target");

    assert!(enabled.enabled);
    assert!(!disabled.enabled);
    assert!(missing_model.is_err());
    assert!(ensure_route_targets_valid(&[blank]).is_err());
}

#[test]
fn route_update_default_thinking_level_distinguishes_omitted_null_and_invalid() {
    let omitted = serde_json::from_value::<UpdateRoute>(json!({})).expect("empty update");
    assert!(omitted.default_thinking_level.is_none());

    let cleared = serde_json::from_value::<UpdateRoute>(json!({"default_thinking_level": null}))
        .expect("explicit null clears the default");
    assert_eq!(cleared.default_thinking_level, Some(None));

    let set = serde_json::from_value::<UpdateRoute>(json!({"default_thinking_level": "high"}))
        .expect("valid Thinking Level");
    assert_eq!(set.default_thinking_level, Some(Some(ThinkingLevel::High)));

    let invalid =
        serde_json::from_value::<UpdateRoute>(json!({"default_thinking_level": "ludicrous"}));
    assert!(invalid.is_err(), "unknown Thinking Level must be rejected");

    let omitted: UpdateRoute = serde_json::from_value(json!({})).expect("omitted patch");
    let cleared: UpdateRoute =
        serde_json::from_value(json!({"display_name": null})).expect("clear display name");
    assert!(omitted.display_name.is_none());
    assert_eq!(cleared.display_name, Some(None));
    assert_eq!(
        serde_json::to_value(&omitted).expect("serialize omitted"),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(&cleared).expect("serialize clear"),
        json!({"display_name": null})
    );
    for field in ["model_id", "balance", "is_enabled", "targets"] {
        let mut invalid = json!({});
        invalid[field] = serde_json::Value::Null;
        assert!(
            serde_json::from_value::<UpdateRoute>(invalid).is_err(),
            "null {field} must fail"
        );
    }
}

#[tokio::test]
async fn route_default_thinking_level_round_trips_and_updates() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "default-thinking-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: Some(ThinkingLevel::High),
            billing: None,
        })
        .await?;
    assert_eq!(route.default_thinking_level.as_deref(), Some("high"));

    // 未提交字段时保留已存值
    let route = admin
        .update_model(
            "default-thinking-route",
            UpdateRoute {
                display_name: Some(Some("Renamed".into())),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(route.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(route.display_name.as_deref(), Some("Renamed"));
    let cleared = admin
        .update_model(
            "default-thinking-route",
            UpdateRoute {
                display_name: Some(None),
                ..Default::default()
            },
        )
        .await?;
    assert!(cleared.display_name.is_none());
    assert_eq!(cleared.targets[0].id, route.targets[0].id);

    // 显式 null 清除
    let route = admin
        .update_model(
            "default-thinking-route",
            UpdateRoute {
                default_thinking_level: Some(None),
                ..Default::default()
            },
        )
        .await?;
    assert!(route.default_thinking_level.is_none());

    // 当前不被 Target 支持的档位仍可保存（保存时仅校验枚举）
    let route = admin
        .update_model(
            "default-thinking-route",
            UpdateRoute {
                default_thinking_level: Some(Some(ThinkingLevel::Xhigh)),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(route.default_thinking_level.as_deref(), Some("xhigh"));
    Ok(())
}

#[tokio::test]
async fn route_configuration_supports_three_targets_priorities_and_failure_defaults()
-> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for model in ["second-model", "third-model"] {
        admin
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    template_id: None,
                    metadata: json!({"id": model, "name": model, "modalities": {"input": ["text"], "output": ["text"]}}),
                },
            )
            .await?;
    }
    let create_target = |model: &str, priority: i32| CreateTarget {
        enabled: true,
        provider_id: provider.id.clone(),
        worker_id: None,
        worker_engine_id: None,
        model: model.into(),
        priority: Some(priority),
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: Vec::new(),
    };
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "layered-route".into(),
            display_name: None,
            balance: None,

            targets: vec![
                create_target("upstream-model", 100_000),
                create_target("second-model", 0),
                create_target("third-model", 0),
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert_eq!(route.balance, "traffic_equalization");
    assert_eq!(route.targets.len(), 3);
    assert_eq!(route.targets[0].priority, 100_000);
    assert!(route.targets[1..].iter().all(|target| target.priority == 0));
    assert!(route.targets.iter().all(|target| {
        target.first_token_timeout_ms == DEFAULT_FIRST_TOKEN_TIMEOUT_MS
            && target.target_retry_budget == DEFAULT_TARGET_RETRY_BUDGET
            && target.target_cooldown_ms == DEFAULT_TARGET_COOLDOWN_MS
    }));

    for valid in [-1, 100_001, i32::MIN, i32::MAX] {
        let route = admin
            .create_model(CreateRoute {
                purpose: stravia_core::db::models::RoutePurpose::Inference,
                model_id: format!("signed-priority-{valid}"),
                display_name: None,
                balance: Some("traffic_equalization".into()),

                targets: vec![create_target("upstream-model", valid)],
                default_thinking_level: None,
                billing: None,
            })
            .await?;
        assert_eq!(route.targets[0].priority, valid);
    }
    let invalid_strategy = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "invalid-strategy".into(),
            display_name: None,
            balance: Some("weighted_random".into()),

            targets: vec![create_target("upstream-model", 0)],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("unknown Scheduling Strategy must be rejected");
    assert!(
        invalid_strategy
            .to_string()
            .contains("Route Scheduling Strategy")
    );
    Ok(())
}

#[tokio::test]
async fn route_configuration_round_trips_disabled_targets_and_requires_one_enabled()
-> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    admin
        .create_manual_provider_model(
            &provider.id,
            "standby-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({"id": "standby-model", "name": "Standby", "modalities": {"input": ["text"], "output": ["text"]}}),
            },
        )
        .await?;
    let target = |model: &str, enabled: bool| CreateTarget {
        provider_id: provider.id.clone(),
        worker_id: None,
        worker_engine_id: None,
        model: model.into(),
        enabled,
        priority: Some(if enabled { -1 } else { i32::MAX }),
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: Vec::new(),
    };

    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "enabled-and-standby".into(),
            display_name: None,
            balance: None,

            targets: vec![
                target("upstream-model", true),
                target("standby-model", false),
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert_eq!(route.targets.len(), 2);
    assert!(
        route
            .targets
            .iter()
            .find(|target| target
                .model()
                .is_some_and(|m| m.as_str() == "upstream-model"))
            .is_some_and(|target| target.enabled)
    );
    assert!(
        route
            .targets
            .iter()
            .find(|target| target
                .model()
                .is_some_and(|m| m.as_str() == "standby-model"))
            .is_some_and(|target| !target.enabled)
    );
    assert_eq!(
        route
            .primary_target()
            .and_then(|target| target.model().map(|m| m.as_str())),
        Some("upstream-model")
    );

    let error = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "all-disabled".into(),
            display_name: None,
            balance: None,

            targets: vec![target("upstream-model", false)],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("Route without an enabled Target must be rejected");
    assert!(error.to_string().contains("enabled Target"));
    Ok(())
}

#[tokio::test]
async fn listed_routes_project_provider_model_names_for_every_target() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    admin
        .create_manual_provider_model(
            &provider.id,
            "standby-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({"id": "standby-model", "name": "Standby", "modalities": {"input": ["text"], "output": ["text"]}}),
            },
        )
        .await?;
    let target = |model: &str, enabled: bool| CreateTarget {
        provider_id: provider.id.clone(),
        worker_id: None,
        worker_engine_id: None,
        model: model.into(),
        enabled,
        priority: None,
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: Vec::new(),
    };
    admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "named-targets".into(),
            display_name: None,
            balance: None,
            targets: vec![
                target("upstream-model", true),
                target("standby-model", false),
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    let routes = serde_json::to_value(admin.list_models().await?)?;
    let route = routes
        .as_array()
        .and_then(|routes| {
            routes
                .iter()
                .find(|route| route["model_id"] == "named-targets")
        })
        .expect("listed Route");
    let name_of = |model: &str| {
        route["targets"]
            .as_array()
            .and_then(|targets| targets.iter().find(|target| target["model"] == model))
            .map(|target| target["model_name"].clone())
    };
    assert_eq!(name_of("upstream-model"), Some(json!("Upstream Model")));
    assert_eq!(name_of("standby-model"), Some(json!("Standby")));
    Ok(())
}

#[tokio::test]
async fn one_click_bind_is_idempotent_and_uses_upstream_id_as_route_id() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let routes = RouteModule::new(&admin.gw);
    let input = RouteBind::OneClick {
        target: RouteBindTarget::Provider {
            provider_id: provider.id.clone(),
            model: "upstream-model".into(),
        },
        purpose: None,
    };

    let first = routes.bind(input.clone()).await?;
    let detail = admin
        .get_provider_model(&provider.id, "upstream-model")
        .await?;
    admin
        .update_provider_model_selection(
            &provider.id,
            "upstream-model",
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceDisabled,
                revision: detail.revision,
            },
        )
        .await?;
    let second = routes.bind(input).await?;

    assert_eq!(first.id, second.id);
    assert_eq!(first.model_id, "upstream-model");
    assert_eq!(first.display_name.as_deref(), Some("Upstream Model"));
    assert_eq!(first.targets[0].priority, 0);
    assert_eq!(second.targets.len(), 1);
    assert_eq!(
        second.targets[0].provider_id().unwrap().as_str(),
        provider.id.as_str()
    );
    assert_eq!(
        second.targets[0].model().unwrap().as_str(),
        "upstream-model"
    );
    assert!(second.targets[0].enabled);
    assert_eq!(second.context_window, Some(200_000));
    assert!(second.supports_image_input);
    Ok(())
}

#[tokio::test]
async fn provider_bind_defaults_to_highest_enabled_exact_peer_then_first_lane() -> anyhow::Result<()>
{
    let (_dir, gateway, incoming) = route_fixture().await?;
    let admin = gateway.admin();
    let other = create_route_provider(&admin, "Other", "anthropic-messages").await?;
    let peer = create_route_provider(&admin, "Peer", "openai-compatible").await?;
    let lower = create_route_provider(&admin, "Lower", "openai-compatible").await?;
    let off = create_route_provider(&admin, "Disabled", "openai-compatible").await?;
    register_output_model(
        &admin,
        &peer.id,
        "different",
        json!({"id":"different", "modalities":{"input":["text"],"output":["text"]}}),
    )
    .await?;
    for (route_id, priority, expected) in [
        ("upstream-model", None, -8),
        ("alias", None, -8),
        ("fallback", None, 10),
        ("explicit", Some(0), 0),
    ] {
        let mut route = modality_route_input(
            route_id,
            &other.id,
            RoutePurpose::Inference,
            &[("upstream-model", true)],
        );
        route.targets[0].priority = Some(10);
        for (provider, model, enabled, lane) in [
            (&peer, "different", true, 4),
            (&off, "upstream-model", false, 99),
            (&lower, "upstream-model", route_id != "fallback", -20),
            (&peer, "upstream-model", route_id != "fallback", -8),
        ] {
            let mut target = route.targets[0].clone();
            target.provider_id = provider.id.clone();
            target.model = model.into();
            target.enabled = enabled;
            target.priority = Some(lane);
            target.config_mode = Some(TargetConfigMode::Shared);
            target.first_token_timeout_ms = Some(if lane == -8 { 42_000 } else { 31_000 });
            route.targets.push(target);
        }
        admin.create_model(route).await?;
        let bound = admin
            .bind_route(BindRouteInput::Provider {
                route_id: (route_id != "upstream-model").then(|| route_id.into()),
                purpose: None,
                provider_id: incoming.id.clone(),
                model: "upstream-model".into(),
                priority,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await?;
        let joined = bound
            .targets
            .iter()
            .find(|t| t.provider_id().is_some_and(|id| id.as_str() == incoming.id))
            .unwrap();
        assert_eq!(joined.priority, expected, "{route_id}");
        if expected == -8 {
            assert_eq!(joined.config_mode, TargetConfigMode::Shared);
            assert_eq!(joined.first_token_timeout_ms, 42_000);
        } else {
            assert_eq!(
                joined.first_token_timeout_ms,
                DEFAULT_FIRST_TOKEN_TIMEOUT_MS
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn provider_bind_selects_lane_before_inheriting_shared_settings() -> anyhow::Result<()> {
    use TargetConfigMode::{Custom, Shared};

    let (_dir, gateway, incoming) = route_fixture().await?;
    let admin = gateway.admin();
    let first = create_route_provider(&admin, "First", "openai-compatible").await?;
    let second = create_route_provider(&admin, "Second", "openai-compatible").await?;
    for (route_id, members, timeout, expected_priority, expected_timeout) in [
        (
            "higher-custom",
            [(Shared, -8), (Custom, 10)],
            None,
            10,
            DEFAULT_FIRST_TOKEN_TIMEOUT_MS,
        ),
        ("same-lane", [(Custom, -8), (Shared, -8)], None, -8, 42_000),
        (
            "override",
            [(Shared, -8), (Shared, -10)],
            Some(25_000),
            -8,
            25_000,
        ),
        (
            "minimum",
            [(Shared, i32::MIN), (Custom, i32::MIN)],
            None,
            i32::MIN,
            31_000,
        ),
    ] {
        let mut route = modality_route_input(
            route_id,
            &first.id,
            RoutePurpose::Inference,
            &[("upstream-model", true), ("upstream-model", true)],
        );
        route.targets[1].provider_id = second.id.clone();
        for ((target, (mode, lane)), ms) in
            route.targets.iter_mut().zip(members).zip([31_000, 42_000])
        {
            target.config_mode = Some(mode);
            target.priority = Some(lane);
            target.first_token_timeout_ms = Some(ms);
        }
        admin.create_model(route).await?;
        let bound = admin
            .bind_route(BindRouteInput::Provider {
                route_id: Some(route_id.into()),
                purpose: None,
                provider_id: incoming.id.clone(),
                model: "upstream-model".into(),
                priority: None,
                first_token_timeout_ms: timeout,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await?;
        let joined = bound
            .targets
            .iter()
            .find(|t| t.provider_id().is_some_and(|id| id.as_str() == incoming.id))
            .unwrap();
        assert_eq!(joined.priority, expected_priority, "{route_id}");
        assert_eq!(
            joined.first_token_timeout_ms, expected_timeout,
            "{route_id}"
        );
        if timeout.is_some() {
            assert_eq!(joined.config_mode, Custom);
        }
    }
    Ok(())
}

#[tokio::test]
async fn batch_bind_distinguishes_vendors_and_exact_models_on_the_same_route() -> anyhow::Result<()>
{
    let (_dir, gateway, incoming) = route_fixture().await?;
    let admin = gateway.admin();
    let other = create_route_provider(&admin, "Other", "openai-compatible").await?;
    let variant = create_route_provider(&admin, "Variant", "openai-compatible").await?;
    let peer = create_route_provider(&admin, "Peer", "openai-compatible").await?;
    register_output_model(
        &admin,
        &incoming.id,
        "another",
        json!({"id":"another", "modalities":{"input":["text"],"output":["text"]}}),
    )
    .await?;
    // 固定相同协议，仅改变存储中的 vendor，隔离专属插件的凭据和发现流程。
    for (provider, vendor) in [
        (&other, "antigravity"),
        (&variant, "codex"),
        (&peer, "codex"),
        (&incoming, "codex"),
    ] {
        gateway
            .storage
            .providers()
            .update(
                &provider.id,
                stravia_core::db::models::UpdateProvider {
                    vendor: Some(vendor.into()),
                    ..Default::default()
                },
            )
            .await?;
    }
    let route = admin.create_model(serde_json::from_value(json!({
        "model_id": "mixed", "purpose": "inference",
        "targets": [
            {"backend_kind":"provider", "provider_id":other.id, "model":"upstream-model", "priority":10},
            {"backend_kind":"provider", "provider_id":variant.id, "model":"vendor/UPSTREAM-MODEL", "priority":4},
            {"backend_kind":"provider", "provider_id":peer.id, "model":"upstream-model", "priority":-8}
        ]
    }))?).await?;
    assert!(
        route
            .targets
            .iter()
            .any(|t| t.model_str() == "vendor/UPSTREAM-MODEL")
    );
    let inputs = ["upstream-model", "another"].map(|model| BindRouteInput::Provider {
        route_id: Some("mixed".into()),
        purpose: None,
        provider_id: incoming.id.clone(),
        model: model.into(),
        priority: None,
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
    });
    admin.bind_routes(inputs.into()).await?;
    let bound = admin.get_model("mixed").await?;
    for (model, priority) in [("upstream-model", -8), ("another", 10)] {
        let joined = bound
            .targets
            .iter()
            .find(|t| {
                t.model_str() == model
                    && t.provider_id().is_some_and(|id| id.as_str() == incoming.id)
            })
            .unwrap();
        assert_eq!(joined.priority, priority, "{model}");
    }
    Ok(())
}

tokio::task_local! {
    pub(super) static PROJECTION_COUNT: std::cell::Cell<usize>;
}

#[test]
fn batch_bind_item_errors_preserve_missing_resources_and_infrastructure_causes()
-> anyhow::Result<()> {
    for params in [Value::Null, json!({}), json!({"item_index": 77})] {
        let error = bind_item_error(
            3,
            AdminErrorKind::NotFound.error("PROVIDER_MODEL_NOT_FOUND", "missing", params),
        );
        let value = error.downcast_ref::<AdminError>().unwrap();
        assert_eq!(value.code, Some("PROVIDER_MODEL_NOT_FOUND"));
        assert_eq!(value.message, "missing");
        assert_eq!(value.params, json!({"item_index":3}));
    }
    let missing = bind_item_error(1, AdminError::missing_model().into());
    let payload = missing.downcast_ref::<AdminError>().unwrap();
    assert_eq!(payload.code, Some("PROVIDER_MODEL_NOT_FOUND"));
    assert_eq!(payload.params["item_index"], 1);
    let io = anyhow::Error::new(std::io::Error::other("disk offline"))
        .context("provider not found: failed read");
    let error = bind_item_error(5, io);
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().to_string(),
        "disk offline"
    );
    assert_eq!(error.to_string(), "provider not found: failed read");
    Ok(())
}

#[tokio::test]
async fn batch_bind_accumulates_targets_and_shared_settings_without_partial_writes()
-> anyhow::Result<()> {
    let (_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let peer = admin
        .create_provider(CreateProvider {
            name: Some("Batch peer".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    for (id, model) in [(&provider.id, "other"), (&peer.id, "upstream-model")] {
        admin.create_manual_provider_model(id, model, CreateManualProviderModel {
            template_id: None,
            metadata: json!({"id": model, "modalities": {"input":["text", "image"], "output":["text"]}}),
        }).await?;
    }
    let bind = |route: &str, id: &str, model: &str, timeout| BindRouteInput::Provider {
        route_id: Some(route.into()),
        purpose: Some(RoutePurpose::Inference),
        provider_id: id.into(),
        model: model.into(),
        priority: (id == provider.id).then_some(if model == "other" { 10 } else { -3 }),
        first_token_timeout_ms: timeout,
        target_retry_budget: None,
        target_cooldown_ms: None,
    };
    let original = admin
        .bind_route(bind("existing", &provider.id, "other", None))
        .await?;
    let mut inputs = vec![];
    for route in ["new", "existing"] {
        inputs.push(bind(route, &provider.id, "upstream-model", Some(42000)));
        inputs.push(bind(route, &peer.id, "upstream-model", None));
        inputs.push(bind(route, &peer.id, "upstream-model", None));
    }
    inputs.push(bind("existing", &peer.id, "missing", None));
    let error = admin.bind_routes(inputs.clone()).await.unwrap_err();
    let payload = error.downcast_ref::<AdminError>().unwrap();
    assert_eq!(payload.params["item_index"], 6);
    assert_eq!(payload.code, Some("PROVIDER_MODEL_NOT_FOUND"));
    assert!(gateway.storage.routes().get("new").await?.is_none());
    assert_eq!(admin.get_model("existing").await?.targets.len(), 1);
    inputs.pop();
    PROJECTION_COUNT
        .scope(std::cell::Cell::new(0), async {
            admin.bind_routes(inputs).await?;
            assert_eq!(
                PROJECTION_COUNT.with(std::cell::Cell::get),
                0,
                "no display probes while staging bindings"
            );
            let routes = admin.list_models().await?;
            assert_eq!(routes.len(), 2);
            assert_eq!(
                PROJECTION_COUNT.with(std::cell::Cell::get),
                2,
                "one projection per final route"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    for (route_id, count) in [("new", 2), ("existing", 3)] {
        let route = admin.get_model(route_id).await?;
        assert_eq!(route.targets.len(), count);
        let group = route
            .targets
            .iter()
            .filter(|t| t.model_str() == "upstream-model")
            .collect::<Vec<_>>();
        assert_eq!(group.len(), 2);
        assert!(
            group
                .iter()
                .all(|t| t.config_mode == TargetConfigMode::Shared
                    && t.first_token_timeout_ms == 42000
                    && t.priority == -3)
        );
        assert!(!group[0].thinking_level_map.is_empty());
        assert_eq!(group[0].thinking_level_map, group[1].thinking_level_map);
        if route_id == "existing" {
            assert_eq!(route.id, original.id);
            assert!(
                route
                    .targets
                    .iter()
                    .any(|t| t.id == original.targets[0].id && t.priority == 10)
            );
        }
    }
    assert!(admin.bind_routes(vec![]).await.is_err());
    assert!(
        admin
            .bind_routes(vec![bind("new", &peer.id, "upstream-model", None); 1025])
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn route_ids_are_compared_exactly_when_binding() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let routes = RouteModule::new(&admin.gw);

    for route_id in ["CaseRoute", "caseroute"] {
        admin
            .create_model(modality_route_input(
                route_id,
                &provider.id,
                stravia_core::db::models::RoutePurpose::Inference,
                &[("upstream-model", true)],
            ))
            .await?;
        routes
            .bind(RouteBind::At {
                route_id: route_id.into(),
                target: RouteBindTarget::Provider {
                    provider_id: provider.id.clone(),
                    model: "upstream-model".into(),
                },
                purpose: None,
                priority: Some(1),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await?;
    }

    let route_ids = routes
        .list()
        .await?
        .into_iter()
        .map(|route| route.model_id)
        .collect::<Vec<_>>();
    assert_eq!(route_ids.len(), 2);
    assert!(route_ids.iter().any(|route_id| route_id == "CaseRoute"));
    assert!(route_ids.iter().any(|route_id| route_id == "caseroute"));
    Ok(())
}

#[tokio::test]
async fn target_models_match_inventory_by_segment_and_case() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    admin
        .create_manual_provider_model(
            &provider.id,
            "zhipuai/glm-4.6",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "zhipuai/glm-4.6",
                    "name": "GLM-4.6",
                    "limit": { "context": 131072, "output": 16384 },
                    "modalities": { "input": ["text"], "output": ["text"] }
                }),
            },
        )
        .await?;
    let create_target = |model: &str| CreateTarget {
        enabled: true,
        provider_id: provider.id.clone(),
        worker_id: None,
        worker_engine_id: None,
        model: model.into(),
        priority: None,
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: Vec::new(),
    };

    // Target model 与清单 ID 仅在最右段与大小写上一致时也能命中
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "glm-4.6".into(),
            display_name: None,
            balance: None,

            targets: vec![create_target("GLM-4.6")],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert_eq!(route.targets.len(), 1);
    assert_eq!(route.targets[0].model().unwrap().as_str(), "GLM-4.6");
    assert_eq!(
        route.targets[0].route_purposes,
        vec![stravia_core::db::models::RoutePurpose::Inference]
    );
    // 能力元数据经宽松匹配解析成功
    assert_eq!(route.context_window, Some(131_072));
    assert!(!route.supports_image_input);

    let mut historical_target = create_target("GLM-4.6");
    historical_target.priority = Some(17);
    historical_target.first_token_timeout_ms = Some(45_000);
    historical_target.target_retry_budget = Some(2);
    historical_target.target_cooldown_ms = Some(91_000);
    let historical = gateway
        .storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: "historical-glm".into(),
            purpose: None,
            display_name: None,
            selection_strategy: "traffic_equalization".into(),
            is_enabled: true,
            targets: Some(vec![historical_target]),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let projected = admin.get_model("historical-glm").await?;
    assert!(projected.targets[0].purpose_mismatch);
    assert_eq!(
        projected.targets[0].route_purposes,
        vec![stravia_core::db::models::RoutePurpose::Inference]
    );
    let repaired = admin
        .update_model(
            "historical-glm",
            UpdateRoute {
                purpose: Some(stravia_core::db::models::RoutePurpose::Inference),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(repaired.targets.len(), 1);
    let retained = &repaired.targets[0];
    assert_eq!(retained.id, historical.targets[0].id);
    assert_eq!(retained.provider_id(), historical.targets[0].provider_id());
    assert_eq!(retained.model().unwrap().as_str(), "GLM-4.6");
    assert!(retained.enabled);
    assert_eq!(retained.priority, 17);
    assert_eq!(retained.first_token_timeout_ms, 45_000);
    assert_eq!(retained.target_retry_budget, 2);
    assert_eq!(retained.target_cooldown_ms, 91_000);
    assert_eq!(
        retained.thinking_level_map,
        historical.targets[0].thinking_level_map
    );
    assert!(!retained.purpose_mismatch);
    Ok(())
}

#[tokio::test]
async fn ambiguous_inventory_segments_keep_target_errors_visible() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for model in ["openai/gpt-4o", "azure/gpt-4o"] {
        admin
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    template_id: None,
                    metadata: json!({ "id": model, "name": model, "modalities": {"input": ["text"], "output": ["text"]} }),
                },
            )
            .await?;
    }
    let create_target = |model: &str| CreateTarget {
        enabled: true,
        provider_id: provider.id.clone(),
        worker_id: None,
        worker_engine_id: None,
        model: model.into(),
        priority: None,
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: None,
        config_mode: None,
        thinking_level_map: Vec::new(),
    };
    let input = |target: CreateTarget| CreateRoute {
        purpose: stravia_core::db::models::RoutePurpose::Inference,
        model_id: "gpt-4o-route".into(),
        display_name: None,
        balance: None,

        targets: vec![target],
        default_thinking_level: None,
        billing: None,
    };

    // 两个清单 ID 的最右段相同，宽松匹配无法区分时保持报错而不是任意选择
    let error = admin
        .create_model(input(create_target("gpt-4o")))
        .await
        .expect_err("ambiguous segment must not bind");
    assert!(
        error.to_string().contains("PROVIDER_MODEL_NOT_FOUND"),
        "unexpected error: {error:?}"
    );
    // 带命名空间的 ID 精确命中不受影响
    admin
        .create_model(input(create_target("openai/gpt-4o")))
        .await?;
    Ok(())
}

#[tokio::test]
async fn bind_treats_case_variants_of_one_inventory_model_as_a_single_target() -> anyhow::Result<()>
{
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let routes = RouteModule::new(&admin.gw);
    admin
        .create_model(modality_route_input(
            "cased-route",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("upstream-model", true)],
        ))
        .await?;

    for provider_model_id in ["upstream-model", "Upstream-Model"] {
        routes
            .bind(RouteBind::At {
                route_id: "cased-route".into(),
                target: RouteBindTarget::Provider {
                    provider_id: provider.id.clone(),
                    model: provider_model_id.into(),
                },
                purpose: None,
                priority: Some(1),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
            })
            .await?;
    }

    let route = routes.get("cased-route").await?;
    assert_eq!(route.targets.len(), 1);
    assert_eq!(route.targets[0].model().unwrap().as_str(), "upstream-model");
    Ok(())
}

#[tokio::test]
async fn route_get_uses_exact_route_id_and_never_storage_id() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let routes = RouteModule::new(&admin.gw);
    let route = admin
        .create_model(modality_route_input(
            "ExactRoute",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("upstream-model", true)],
        ))
        .await?;

    assert_eq!(routes.get("ExactRoute").await?.id, route.id);
    assert!(routes.get("exactroute").await.is_err());
    assert!(routes.get(&route.id).await.is_err());
    let cache = gateway.model_cache.load();
    assert!(cache.match_model("ExactRoute").is_some());
    assert!(cache.match_model("exactroute").is_none());
    assert!(cache.match_model(&route.id).is_none());
    Ok(())
}

#[tokio::test]
async fn target_statuses_combine_provider_and_exact_model_allowance_suspensions()
-> anyhow::Result<()> {
    let (_directory, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for id in ["other-model", "expired-model"] {
        register_output_model(
            &admin,
            &provider.id,
            id,
            json!({
                "modalities": {"input": ["text"], "output": ["text"]}
            }),
        )
        .await?;
    }
    admin
        .create_model(modality_route_input(
            "allowance-status",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[
                ("upstream-model", true),
                ("other-model", true),
                ("expired-model", true),
            ],
        ))
        .await?;
    let providers = gateway.storage.providers();
    let now = chrono::Utc::now();
    for (id, until) in [
        ("upstream-model", now.timestamp_millis() + 3_600_000),
        ("expired-model", now.timestamp_millis() - 1),
    ] {
        providers
            .record_model_allowance_suspension(&provider.id, id, now.timestamp_micros(), until)
            .await?;
    }
    let statuses =
        serde_json::to_value(admin.get_model_target_statuses("allowance-status").await?)?;
    let states: std::collections::BTreeMap<_, _> = statuses
        .as_array()
        .expect("statuses")
        .iter()
        .map(|status| {
            (
                status["model"].as_str().expect("model"),
                status["allowance_suspended"].as_bool().expect("suspended"),
            )
        })
        .collect();
    assert_eq!(
        states,
        std::collections::BTreeMap::from([
            ("upstream-model", true),
            ("other-model", false),
            ("expired-model", false),
        ])
    );
    let guards = vec!["credits".to_owned()];
    providers
        .replace_guarded_allowance_keys(&provider.id, &guards)
        .await?;
    let current = providers.get(&provider.id).await?.expect("provider");
    assert!(
        providers
            .write_allowance_suspension(
                &provider.id,
                stravia_core::db::models::ProviderCredentialVersion {
                    provider_revision: current.revision,
                    oauth_status_version: None,
                },
                &stravia_core::db::models::AllowanceSuspensionState {
                    suspended: true,
                    suspended_at: Some(now.to_rfc3339()),
                    triggered_keys: guards.clone(),
                    earliest_reset_at: None,
                    evidence_completed_at: now.timestamp_micros(),
                },
                &guards,
            )
            .await?
    );
    admin
        .clear_provider_model_allowance_suspensions(&provider.id, None)
        .await?;
    for status in serde_json::to_value(admin.get_model_target_statuses("allowance-status").await?)?
        .as_array()
        .expect("statuses")
    {
        assert_eq!(
            status["allowance_suspended"], true,
            "the Provider guard remains independent"
        );
    }
    Ok(())
}

#[tokio::test]
async fn target_statuses_report_provider_disabled_state() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    admin
        .create_model(modality_route_input(
            "DisabledProviderRoute",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("upstream-model", true)],
        ))
        .await?;

    let enabled_statuses = serde_json::to_value(
        admin
            .get_model_target_statuses("DisabledProviderRoute")
            .await?,
    )?;
    assert_eq!(enabled_statuses[0]["provider_disabled"], false);

    admin
        .update_provider(
            &provider.id,
            stravia_core::db::models::UpdateProvider {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    let disabled_statuses = serde_json::to_value(
        admin
            .get_model_target_statuses("DisabledProviderRoute")
            .await?,
    )?;
    assert_eq!(disabled_statuses[0]["provider_disabled"], true);

    admin
        .update_provider(
            &provider.id,
            stravia_core::db::models::UpdateProvider {
                is_enabled: Some(true),
                ..Default::default()
            },
        )
        .await?;
    let reenabled_statuses = serde_json::to_value(
        admin
            .get_model_target_statuses("DisabledProviderRoute")
            .await?,
    )?;
    assert_eq!(reenabled_statuses[0]["provider_disabled"], false);
    Ok(())
}

#[tokio::test]
async fn target_statuses_use_exact_route_id_and_never_storage_id() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let route = admin
        .create_model(modality_route_input(
            "ExactRoute",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("upstream-model", true)],
        ))
        .await?;

    let statuses = admin.get_model_target_statuses("ExactRoute").await?;
    assert_eq!(
        statuses
            .iter()
            .map(RouteTargetStatus::target_id)
            .collect::<Vec<_>>(),
        route
            .targets
            .iter()
            .map(|target| target.id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(admin.get_model_target_statuses("exactroute").await.is_err());
    assert!(admin.get_model_target_statuses(&route.id).await.is_err());
    Ok(())
}

#[tokio::test]
async fn route_display_name_is_optional_normalized_and_not_an_identity() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let create = |model_id: &str| CreateRoute {
        purpose: stravia_core::db::models::RoutePurpose::Inference,
        model_id: model_id.into(),
        display_name: Some("  Shared label  ".into()),
        balance: Some("priority".into()),
        targets: vec![CreateTarget {
            provider_id: provider.id.clone(),
            worker_id: None,
            worker_engine_id: None,
            model: "upstream-model".into(),
            enabled: true,
            priority: None,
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

    let first = admin
        .create_model(create("  CaseSensitive/Model  "))
        .await?;
    let second = admin.create_model(create("other-model")).await?;
    assert_eq!(first.model_id, "CaseSensitive/Model");
    assert_eq!(first.balance, "traffic_equalization");
    assert_eq!(first.display_name.as_deref(), Some("Shared label"));
    assert_eq!(second.display_name.as_deref(), Some("Shared label"));

    let renamed = admin
        .update_model(
            &first.model_id,
            UpdateRoute {
                display_name: Some(Some("   ".into())),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(renamed.id, first.id);
    assert_eq!(renamed.model_id, "CaseSensitive/Model");
    assert!(renamed.display_name.is_none());
    assert_eq!(renamed.effective_display_name(), "CaseSensitive/Model");
    assert!(admin.get_model("casesensitive/model").await.is_err());
    assert_eq!(
        gateway
            .model_cache
            .load()
            .match_model("CaseSensitive/Model")
            .expect("cached Route")
            .id,
        first.id
    );
    Ok(())
}

#[tokio::test]
async fn unavailable_provider_model_cannot_be_bound_as_a_new_target() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let detail = admin
        .get_provider_model(&provider.id, "upstream-model")
        .await?;
    admin
        .update_provider_model_selection(
            &provider.id,
            "upstream-model",
            UpdateProviderModelSelection {
                policy: ProviderModelSelectionPolicy::ForceDisabled,
                revision: detail.revision,
            },
        )
        .await?;
    assert!(
        admin
            .get_provider_model(&provider.id, "upstream-model")
            .await?
            .route_purposes
            .is_empty()
    );
    assert!(
        admin
            .list_provider_models(&provider.id)
            .await?
            .models
            .into_iter()
            .find(|model| model.id == "upstream-model")
            .expect("registered model")
            .route_purposes
            .is_empty()
    );

    let error = RouteModule::new(&admin.gw)
        .bind(RouteBind::OneClick {
            target: RouteBindTarget::Provider {
                provider_id: provider.id.clone(),
                model: "upstream-model".into(),
            },
            purpose: None,
        })
        .await
        .expect_err("unavailable Provider Model must be rejected");

    assert!(error.to_string().contains("not available"));
    let change_error = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "manual-route".into(),
            display_name: None,
            balance: None,

            targets: vec![CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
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
        .expect_err("Route change must enforce Effective Availability");
    assert!(change_error.to_string().contains("not available"));
    assert!(admin.list_models().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn missing_provider_model_cannot_be_added_as_a_new_target() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();

    let error = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "missing-model-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "missing-model".into(),
                enabled: true,
                priority: None,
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
        .expect_err("a Target requires a Provider Model snapshot");

    assert!(error.to_string().contains("PROVIDER_MODEL_NOT_FOUND"));
    assert!(admin.list_models().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn unbinding_the_last_target_deletes_the_route() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    let routes = RouteModule::new(&admin.gw);
    routes
        .bind(RouteBind::OneClick {
            target: RouteBindTarget::Provider {
                provider_id: provider.id.clone(),
                model: "upstream-model".into(),
            },
            purpose: None,
        })
        .await?;

    let remaining = routes
        .unbind(RouteUnbind {
            route_id: "upstream-model".into(),
            target: RouteUnbindTarget::Provider {
                provider_id: provider.id,
                model: "upstream-model".into(),
            },
        })
        .await?;

    assert!(remaining.is_none());
    assert!(admin.list_models().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn route_generates_seven_rows_seeds_levels_and_resets_one_override() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    admin
        .create_manual_provider_model(
            &provider.id,
            "effort-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "effort-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["none", "low", "high", "max"]
                }),
            },
        )
        .await?;
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "thinking-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "effort-model".into(),
                enabled: true,
                priority: None,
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
        .await?;

    assert_eq!(route.targets[0].thinking_level_map.len(), 7);
    assert_eq!(
        route.supported_thinking_levels,
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::High,
            ThinkingLevel::Max
        ]
    );
    assert_eq!(
        mapping_control(&route.targets[0].thinking_level_map, ThinkingLevel::Minimal),
        Some(&stravia_runtime_contract::thinking::TargetThinkingControl::Hidden)
    );

    let mut targets = route_targets_for_update(&route);
    let low = targets[0]
        .thinking_level_map
        .iter_mut()
        .find(|row| row.level == ThinkingLevel::Low)
        .expect("low row");
    low.control = stravia_runtime_contract::thinking::TargetThinkingControl::Hidden;
    let updated = admin
        .update_model(
            &route.model_id,
            UpdateRoute {
                targets: Some(targets),
                ..UpdateRoute::default()
            },
        )
        .await?;
    assert_eq!(
        updated.supported_thinking_levels,
        vec![ThinkingLevel::Off, ThinkingLevel::High, ThinkingLevel::Max]
    );
    let low = updated.targets[0]
        .thinking_level_map
        .iter()
        .find(|row| row.level == ThinkingLevel::Low)
        .expect("low row");
    assert_eq!(low.source, ThinkingMappingSource::Overridden);

    let reset = admin
        .reset_target_thinking_mapping(&route.model_id, &updated.targets[0].id, ThinkingLevel::Low)
        .await?;
    let low = reset.targets[0]
        .thinking_level_map
        .iter()
        .find(|row| row.level == ThinkingLevel::Low)
        .expect("low row");
    assert_eq!(low.source, ThinkingMappingSource::Generated);
    assert_eq!(
        low.control,
        stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
            value: "low".into()
        }
    );
    assert_eq!(
        reset.supported_thinking_levels,
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::High,
            ThinkingLevel::Max
        ]
    );
    Ok(())
}

#[tokio::test]
async fn open_responses_accepts_max_effort_map() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture_with_protocol("open-responses").await?;
    let admin = gateway.admin();
    admin
        .create_manual_provider_model(
            &provider.id,
            "max-effort-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "max-effort-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["none", "max"]
                }),
            },
        )
        .await?;

    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "max-effort-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "max-effort-model".into(),
                enabled: true,
                priority: None,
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
        .await?;

    assert_eq!(
        mapping_control(&route.targets[0].thinking_level_map, ThinkingLevel::Max),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "max".into()
            }
        )
    );
    Ok(())
}

async fn create_effort_route(
    vendor: &str,
    model: &str,
    protocol: &str,
    declared_efforts: Option<Vec<&str>>,
    submit_efforts: Option<Vec<stravia_core::thinking::ThinkingLevelMapping>>,
) -> anyhow::Result<RouteConfig> {
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        },
        std::sync::Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await?;
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some(format!("{vendor} Route Test Provider")),
            source: ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: "default".into(),
                protocol: Some(protocol.into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "route-fixture-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let mut metadata = json!({
        "id": model,
        "capabilities": ["infer"],
        "modalities": {"input": ["text"], "output": ["text"]},
    });
    if let Some(efforts) = declared_efforts {
        metadata["reasoning_efforts"] = json!(efforts);
    }
    admin
        .create_manual_provider_model(
            &provider.id,
            model,
            CreateManualProviderModel {
                template_id: None,
                metadata,
            },
        )
        .await?;

    admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: model.into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: model.into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: submit_efforts.unwrap_or_default(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
}

#[tokio::test]
async fn toggle_vendor_model_binds_via_canonical_off_and_high_efforts() -> anyhow::Result<()> {
    let route = create_effort_route(
        "xiaomi",
        "mimo-v2.5",
        "openai-compatible",
        Some(vec!["none", "high"]),
        None,
    )
    .await?;

    assert_eq!(
        route.supported_thinking_levels,
        vec![ThinkingLevel::Off, ThinkingLevel::High]
    );
    Ok(())
}

#[tokio::test]
async fn unknown_protocol_does_not_inherit_open_responses_controls() -> anyhow::Result<()> {
    let route = create_effort_route(
        "openai-compatible",
        "unknown-wire-model",
        "vendor-private-wire",
        None,
        None,
    )
    .await?;

    assert!(route.supported_thinking_levels.is_empty());
    assert!(
        route.targets[0]
            .thinking_level_map
            .iter()
            .all(|row| row.control.is_hidden())
    );
    Ok(())
}

#[tokio::test]
async fn strict_reasoning_efforts_rejects_undeclared_submitted_effort() {
    use stravia_runtime_contract::thinking::TargetThinkingControl;

    let error = create_effort_route(
        "openai-compatible",
        "strict-effort-model",
        "openai-compatible",
        Some(vec!["none", "high"]),
        Some(vec![stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Medium,
            control: TargetThinkingControl::Effort {
                value: "medium".into(),
            },
            source: ThinkingMappingSource::Overridden,
        }]),
    )
    .await
    .expect_err("undeclared effort must fail closed when reasoning_efforts is declared");
    let payload = error.downcast_ref::<AdminError>().unwrap();

    assert_eq!(payload.code, Some("THINKING_CONTROL_UNREPRESENTABLE"));
    assert_eq!(payload.params["levels"], serde_json::json!(["medium"]));
    assert_eq!(payload.params["controls"], serde_json::json!(["effort"]));
    assert_eq!(
        payload.params["supported_controls"],
        serde_json::json!(["effort", "hidden"])
    );
}

#[tokio::test]
async fn unknown_protocol_rejects_submitted_effort_when_model_declares_none() {
    use stravia_runtime_contract::thinking::TargetThinkingControl;

    let error = create_effort_route(
        "openai-compatible",
        "unknown-wire-model",
        "vendor-private-wire",
        None,
        Some(vec![stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::High,
            control: TargetThinkingControl::Effort {
                value: "high".into(),
            },
            source: ThinkingMappingSource::Overridden,
        }]),
    )
    .await
    .expect_err("unknown protocol without declared reasoning_efforts must reject Effort");
    let payload = error.downcast_ref::<AdminError>().unwrap();

    assert_eq!(payload.code, Some("THINKING_CONTROL_UNREPRESENTABLE"));
    assert_eq!(payload.params["levels"], serde_json::json!(["high"]));
    assert_eq!(payload.params["controls"], serde_json::json!(["effort"]));
    assert_eq!(
        payload.params["supported_controls"],
        serde_json::json!(["hidden"])
    );
}

#[tokio::test]
async fn gemini_accepts_generated_effort_maps() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        },
        std::sync::Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await?;
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Gemini Route Test Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("google-gemini".into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    admin
        .create_manual_provider_model(
            &provider.id,
            "gemini-effort-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "gemini-effort-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["low", "high"]
                }),
            },
        )
        .await?;

    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "gemini-thinking-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "gemini-effort-model".into(),
                enabled: true,
                priority: None,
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
        .await?;

    assert_eq!(
        route.supported_thinking_levels,
        vec![ThinkingLevel::Low, ThinkingLevel::High]
    );
    Ok(())
}

#[tokio::test]
async fn supported_levels_are_the_union_of_enabled_targets() -> anyhow::Result<()> {
    let (_data_dir, gateway, provider) = route_fixture().await?;
    let admin = gateway.admin();
    for (model, values, context, input_modalities) in [
        (
            "wide-effort-model",
            vec!["none", "low", "high", "max"],
            200_000,
            vec!["text", "image"],
        ),
        (
            "narrow-effort-model",
            vec!["low", "high"],
            128_000,
            vec!["text"],
        ),
    ] {
        admin
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    template_id: None,
                    metadata: json!({
                        "id": model,
                        "reasoning_efforts": values,
                        "limit": {
                            "context": context
                        },
                        "modalities": {
                            "input": input_modalities,
                            "output": ["text"]
                        }
                    }),
                },
            )
            .await?;
    }

    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "union-route".into(),
            display_name: None,
            balance: None,

            targets: vec![
                CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "wide-effort-model".into(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
                CreateTarget {
                    provider_id: provider.id,
                    worker_id: None,
                    worker_engine_id: None,
                    model: "narrow-effort-model".into(),
                    enabled: true,
                    priority: Some(1),
                    first_token_timeout_ms: None,
                    target_retry_budget: None,
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: Vec::new(),
                },
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    assert_eq!(
        route.supported_thinking_levels,
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ]
    );
    assert_eq!(route.context_window, Some(128_000));
    assert!(!route.supports_image_input);
    Ok(())
}

#[tokio::test]
async fn regenerate_updates_derived_supported_levels() -> anyhow::Result<()> {
    let (_data_dir, gateway, _provider) = route_fixture().await?;
    let admin = gateway.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("Toggle Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("anthropic-messages".into()),
                base_url: "http://127.0.0.1:9".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    admin
        .create_manual_provider_model(
            &provider.id,
            "toggle-model",
            CreateManualProviderModel {
                template_id: None,
                metadata: json!({
                    "id": "toggle-model",
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "reasoning_efforts": ["none", "medium"]
                }),
            },
        )
        .await?;
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "toggle-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "toggle-model".into(),
                enabled: true,
                priority: None,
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
        .await?;
    let mut targets = route_targets_for_update(&route);
    let high = targets[0]
        .thinking_level_map
        .iter_mut()
        .find(|row| row.level == ThinkingLevel::High)
        .expect("high row");
    // 目标仅声明 ["none", "medium"]；手工把 high 映射到已声明候选 medium，随后 regenerate 应还原为 hidden。
    high.control = stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
        value: "medium".into(),
    };
    let updated = admin
        .update_model(
            &route.model_id,
            UpdateRoute {
                targets: Some(targets),
                ..UpdateRoute::default()
            },
        )
        .await?;
    assert_eq!(
        updated.supported_thinking_levels,
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Medium,
            ThinkingLevel::High
        ]
    );

    assert_eq!(
        updated.targets[0]
            .thinking_level_map
            .iter()
            .find(|row| row.level == ThinkingLevel::High)
            .expect("high row")
            .source,
        ThinkingMappingSource::Overridden
    );
    let regenerated = admin
        .regenerate_target_thinking_map(&route.model_id, &updated.targets[0].id)
        .await?;
    assert_eq!(
        regenerated.supported_thinking_levels,
        vec![ThinkingLevel::Off, ThinkingLevel::Medium]
    );
    assert!(
        regenerated.targets[0]
            .thinking_level_map
            .iter()
            .all(|row| row.source == ThinkingMappingSource::Generated)
    );
    Ok(())
}

#[tokio::test]
async fn target_config_mode_round_trips_rejects_shared_conflicts_and_regenerates_group_atomically()
-> anyhow::Result<()> {
    let (_data_dir, gateway, provider_a) =
        route_fixture_with_protocol("anthropic-messages").await?;
    let admin = gateway.admin();
    let create_provider = |name: &str| {
        let admin = admin.clone();
        let name = name.to_string();
        async move {
            admin
                .create_provider(CreateProvider {
                    name: Some(name),
                    source: ProviderSourceInput::Custom {
                        vendor: "custom".into(),
                        channel: "default".into(),
                        protocol: Some("anthropic-messages".into()),
                        base_url: "http://127.0.0.1:9".into(),
                        models_source: None,
                        static_models: None,
                    },
                    credential: ProviderCredentialInput::None,
                    vendor_options: Default::default(),
                    rpm_limit: None,
                    proxy_mode: "none".into(),
                })
                .await
        }
    };
    let provider_b = create_provider("Pool B").await?;
    let provider_c = create_provider("Pool C (no max)").await?;

    for (pid, efforts) in [
        (
            &provider_a.id,
            json!(["none", "low", "medium", "high", "max"]),
        ),
        (
            &provider_b.id,
            json!(["none", "low", "medium", "high", "max"]),
        ),
        (&provider_c.id, json!(["none", "low", "medium", "high"])),
    ] {
        admin
            .create_manual_provider_model(
                pid,
                "gemini-4-neon",
                CreateManualProviderModel {
                    template_id: None,
                    metadata: json!({
                        "id": "gemini-4-neon",
                        "modalities": {"input": ["text"], "output": ["text"]},
                        "reasoning_efforts": efforts,
                    }),
                },
            )
            .await?;
    }

    // 显式声明为 shared 但参数冲突必须返回 TARGET_GROUP_CONFIG_CONFLICT。
    let conflict = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "shared-pool".into(),
            display_name: None,
            balance: None,
            targets: vec![
                CreateTarget {
                    provider_id: provider_a.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "gemini-4-neon".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(300_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: Vec::new(),
                },
                CreateTarget {
                    provider_id: provider_b.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "gemini-4-neon".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(60_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: Vec::new(),
                },
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("conflicting shared targets must fail");
    let conflict_payload = conflict.downcast_ref::<AdminError>().unwrap();
    assert_eq!(conflict_payload.code, Some("TARGET_GROUP_CONFIG_CONFLICT"));

    // A + C 共享（300s），B 独立覆盖（60s）；共同可用思考档位（不含 max，因 C 不支持 max）。
    let shared_map = vec![
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Off,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Minimal,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Low,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Medium,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "medium".into(),
            },
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::High,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Xhigh,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
        stravia_core::thinking::ThinkingLevelMapping {
            level: ThinkingLevel::Max,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        },
    ];
    // 显式路由和层级不应使共享配置失效；即使覆盖值正好等于系统默认值，也必须尊重它。
    let mut lane = modality_route_input(
        "alternate-pool",
        &provider_a.id,
        RoutePurpose::Inference,
        &[("gemini-4-neon", true)],
    );
    let peer = &mut lane.targets[0];
    peer.priority = Some(-8);
    peer.first_token_timeout_ms = Some(42_000);
    peer.target_retry_budget = Some(3);
    peer.target_cooldown_ms = Some(9_000);
    peer.thinking_level_map = shared_map.clone();
    peer.config_mode = Some(TargetConfigMode::Shared);
    admin.create_model(lane).await?;
    let bind = |id: &str, timeout| BindRouteInput::Provider {
        route_id: Some("alternate-pool".into()),
        purpose: None,
        provider_id: id.into(),
        model: "gemini-4-neon".into(),
        priority: Some(-8),
        first_token_timeout_ms: timeout,
        target_retry_budget: None,
        target_cooldown_ms: None,
    };
    let joined = admin.bind_route(bind(&provider_b.id, None)).await?;
    let member = target_by(&joined, &provider_b.id);
    assert_eq!(member.config_mode, TargetConfigMode::Shared);
    assert_eq!(member.priority, -8);
    assert_eq!(member.first_token_timeout_ms, 42_000);
    assert_eq!(member.target_retry_budget, 3);
    assert_eq!(member.target_cooldown_ms, 9_000);
    assert_eq!(member.thinking_level_map, shared_map);
    let custom = admin
        .bind_route(bind(&provider_c.id, Some(DEFAULT_FIRST_TOKEN_TIMEOUT_MS)))
        .await?;
    let independent = target_by(&custom, &provider_c.id);
    assert_eq!(independent.config_mode, TargetConfigMode::Custom);
    assert_eq!(
        independent.first_token_timeout_ms,
        DEFAULT_FIRST_TOKEN_TIMEOUT_MS
    );

    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "shared-pool".into(),
            display_name: None,
            balance: None,
            targets: vec![
                CreateTarget {
                    provider_id: provider_a.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "gemini-4-neon".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(300_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: shared_map.clone(),
                },
                CreateTarget {
                    provider_id: provider_b.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "gemini-4-neon".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(60_000),
                    target_retry_budget: Some(3),
                    target_cooldown_ms: Some(90_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Custom),
                    thinking_level_map: shared_map.clone(),
                },
                CreateTarget {
                    provider_id: provider_c.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "gemini-4-neon".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(300_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: shared_map,
                },
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    fn target_by<'a>(
        route: &'a stravia_core::db::models::RouteConfig,
        pid: &str,
    ) -> &'a stravia_core::db::models::TargetConfig {
        route
            .targets
            .iter()
            .find(|t| t.provider_id().is_some_and(|id| id.as_str() == pid))
            .expect("target")
    }
    assert_eq!(
        target_by(&route, &provider_a.id).config_mode,
        TargetConfigMode::Shared
    );
    assert_eq!(
        target_by(&route, &provider_b.id).config_mode,
        TargetConfigMode::Custom
    );
    assert_eq!(
        target_by(&route, &provider_c.id).config_mode,
        TargetConfigMode::Shared
    );

    // 组级重新生成（include_custom = false）：A 和 C 一起恢复为共同可写交集（含 high、不含 max），B 保持独立不受影响。
    let regenerated = admin
        .regenerate_target_group_thinking_map(
            &route.model_id,
            TargetGroupThinkingRegenerateInput {
                enabled: true,
                priority: 0,
                model: "gemini-4-neon".into(),
                provider_type: Some("custom:anthropic-messages".into()),
                include_custom: false,
            },
        )
        .await?;
    let ta = target_by(&regenerated, &provider_a.id);
    let tb = target_by(&regenerated, &provider_b.id);
    let tc = target_by(&regenerated, &provider_c.id);
    assert_eq!(
        mapping_control(&ta.thinking_level_map, ThinkingLevel::High),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into()
            }
        )
    );
    assert_eq!(
        mapping_control(&tc.thinking_level_map, ThinkingLevel::High),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into()
            }
        )
    );
    // C 不支持 max，因此共享组的 max 回退为 Hidden，保证 A 与 C 一致。
    assert_eq!(
        mapping_control(&ta.thinking_level_map, ThinkingLevel::Max),
        Some(&stravia_runtime_contract::thinking::TargetThinkingControl::Hidden)
    );
    assert_eq!(
        mapping_control(&tc.thinking_level_map, ThinkingLevel::Max),
        Some(&stravia_runtime_contract::thinking::TargetThinkingControl::Hidden)
    );
    // B 是 custom，未勾选 include_custom 时仍保留原先 Hidden 的 high。
    assert_eq!(
        mapping_control(&tb.thinking_level_map, ThinkingLevel::High),
        Some(&stravia_runtime_contract::thinking::TargetThinkingControl::Hidden)
    );
    assert_eq!(tb.config_mode, TargetConfigMode::Custom);
    assert_eq!(tb.first_token_timeout_ms, 60_000);

    // 组级单行重置（include_custom = true）：连同 B 一起重置 high 为共同可写生成值。
    let reset_all = admin
        .reset_target_group_thinking_mapping(
            &route.model_id,
            TargetGroupThinkingResetInput {
                enabled: true,
                priority: 0,
                model: "gemini-4-neon".into(),
                provider_type: Some("custom:anthropic-messages".into()),
                level: ThinkingLevel::High,
                include_custom: true,
            },
        )
        .await?;
    assert_eq!(
        mapping_control(
            &target_by(&reset_all, &provider_b.id).thinking_level_map,
            ThinkingLevel::High,
        ),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into()
            }
        )
    );
    Ok(())
}

#[tokio::test]
async fn target_groups_are_scoped_by_provider_type_and_model_id() -> anyhow::Result<()> {
    let (_data_dir, gw, _initial) = route_fixture().await?;
    let admin = gw.admin();

    let create_custom_provider = |name: &str, protocol: &str| {
        let admin = admin.clone();
        let name = name.to_owned();
        let protocol = protocol.to_owned();
        async move {
            admin
                .create_provider(CreateProvider {
                    name: Some(name),
                    source: ProviderSourceInput::Custom {
                        vendor: "custom".into(),
                        channel: "default".into(),
                        protocol: Some(protocol),
                        base_url: "http://127.0.0.1:9".into(),
                        models_source: None,
                        static_models: None,
                    },
                    credential: ProviderCredentialInput::None,
                    vendor_options: Default::default(),
                    rpm_limit: None,
                    proxy_mode: "none".into(),
                })
                .await
        }
    };
    let anth_a = create_custom_provider("Anthropic A", "anthropic-messages").await?;
    let anth_b = create_custom_provider("Anthropic B", "anthropic-messages").await?;
    let oai_a = create_custom_provider("OpenAI A", "openai-compatible").await?;

    for pid in [&anth_a.id, &anth_b.id, &oai_a.id] {
        admin
            .create_manual_provider_model(
                pid,
                "shared-model-id",
                CreateManualProviderModel {
                    template_id: None,
                    metadata: json!({
                        "id": "shared-model-id",
                        "modalities": {"input": ["text"], "output": ["text"]},
                        "reasoning_efforts": ["low", "medium", "high"],
                    }),
                },
            )
            .await?;
    }

    let hidden_all: Vec<_> = ThinkingLevel::ALL
        .into_iter()
        .map(|level| stravia_core::thinking::ThinkingLevelMapping {
            level,
            control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
            source: ThinkingMappingSource::Overridden,
        })
        .collect();

    // 同一层、同一 model ID，但不同 provider 类型（custom:anthropic-messages vs custom:openai-compatible）
    // 可以各自独立保持 shared 且拥有不同超时，不触发 TARGET_GROUP_CONFIG_CONFLICT。
    let route = admin
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "cross-provider-route".into(),
            display_name: None,
            balance: None,
            targets: vec![
                CreateTarget {
                    provider_id: anth_a.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "shared-model-id".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(300_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: hidden_all.clone(),
                },
                CreateTarget {
                    provider_id: anth_b.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "shared-model-id".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(300_000),
                    target_retry_budget: Some(5),
                    target_cooldown_ms: Some(120_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: hidden_all.clone(),
                },
                CreateTarget {
                    provider_id: oai_a.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "shared-model-id".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: Some(45_000),
                    target_retry_budget: Some(2),
                    target_cooldown_ms: Some(30_000),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: hidden_all,
                },
            ],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    // 按 provider_type 触发组级重新生成时，只更新 anthropic-messages 组，不影响 openai-compatible 组。
    let regenerated = admin
        .regenerate_target_group_thinking_map(
            &route.model_id,
            TargetGroupThinkingRegenerateInput {
                enabled: true,
                priority: 0,
                model: "shared-model-id".into(),
                provider_type: Some("custom:anthropic-messages".into()),
                include_custom: false,
            },
        )
        .await?;

    let target_by = |pid: &str| {
        regenerated
            .targets
            .iter()
            .find(|t| t.provider_id().is_some_and(|id| id.as_str() == pid))
            .expect("target")
    };
    assert_eq!(
        mapping_control(
            &target_by(&anth_a.id).thinking_level_map,
            ThinkingLevel::High
        ),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into()
            }
        )
    );
    assert_eq!(
        mapping_control(
            &target_by(&anth_b.id).thinking_level_map,
            ThinkingLevel::High
        ),
        Some(
            &stravia_runtime_contract::thinking::TargetThinkingControl::Effort {
                value: "high".into()
            }
        )
    );
    assert_eq!(
        mapping_control(
            &target_by(&oai_a.id).thinking_level_map,
            ThinkingLevel::High
        ),
        Some(&stravia_runtime_contract::thinking::TargetThinkingControl::Hidden)
    );
    assert_eq!(target_by(&oai_a.id).first_token_timeout_ms, 45_000);
    assert_eq!(target_by(&oai_a.id).config_mode, TargetConfigMode::Shared);

    Ok(())
}

#[tokio::test]
async fn worker_engine_routes_enforce_capabilities_and_skip_non_inference_thinking_maps()
-> anyhow::Result<()> {
    use stravia_worker_contract::{
        DeploymentMode, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind, NodePolicy,
        WorkerAdminState,
    };

    let (_dir, gateway, provider) = route_fixture_with_protocol("anthropic-messages").await?;
    let admin = gateway.admin();

    let worker = gateway
        .storage
        .workers()
        .create_worker(stravia_worker::CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "Audio Node".into(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker.id,
            &[
                stravia_worker::ReportedWorkerModel {
                    engine_id: "kokoro".into(),
                    model_id: "kokoro-82m".into(),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                        ..Default::default()
                    },
                    source: None,
                    disk_bytes: 1024,
                    last_reported_at: 1_000,
                },
                stravia_worker::ReportedWorkerModel {
                    engine_id: "whisper".into(),
                    model_id: "large-v3".into(),
                    install_state: ModelInstallState::Ready,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
                        ..Default::default()
                    },
                    source: None,
                    disk_bytes: 2048,
                    last_reported_at: 1_000,
                },
            ],
            1_000,
        )
        .await?;

    // 1. Explicit capability check rejects STT model on Inference and AudioSpeech routes.
    let err_inf = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "bad-stt-inf".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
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
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("STT worker model must be rejected for Inference route");
    assert!(err_inf.to_string().contains("ROUTE_PURPOSE_MISMATCH"));

    let err_tts = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: "bad-stt-tts".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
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
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("STT worker model must be rejected for AudioSpeech route");
    assert!(err_tts.to_string().contains("ROUTE_PURPOSE_MISMATCH"));

    // 2. Valid AudioSpeech route with WorkerEngine + max_queue_wait_ms preserves binding and skips thinking map.
    let tts_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: "tts-local".into(),
            display_name: Some("Local Kokoro TTS".into()),
            balance: Some("latency_preference".into()),
            targets: vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("kokoro".into()),
                model: "kokoro-82m".into(),
                enabled: true,
                priority: Some(10),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: Some(2_500),
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert_eq!(tts_route.purpose, Some(RoutePurpose::AudioSpeech));
    assert!(tts_route.supported_thinking_levels.is_empty());
    assert_eq!(tts_route.targets[0].provider_id(), None);
    assert_eq!(
        tts_route.targets[0].worker_id().map(|id| id.as_str()),
        Some(worker.id.as_str())
    );
    assert_eq!(
        tts_route.targets[0]
            .worker_engine_id()
            .map(|id| id.as_str()),
        Some("kokoro")
    );
    assert_eq!(tts_route.targets[0].max_queue_wait_ms, Some(2_500));
    assert!(tts_route.targets[0].thinking_level_map.is_empty());

    // Thinking map regeneration is forbidden on non-inference routes.
    assert!(
        admin
            .regenerate_target_group_thinking_map(
                &tts_route.model_id,
                TargetGroupThinkingRegenerateInput {
                    enabled: true,
                    priority: 10,
                    model: "kokoro-82m".into(),
                    provider_type: None,
                    include_custom: false,
                },
            )
            .await
            .is_err()
    );

    // 3. Cloud STT-only model (["audio_transcription"]) must also be rejected on Inference routes.
    register_output_model(
        &admin,
        &provider.id,
        "stt-cloud",
        json!({
            "modalities": {"input": ["audio"], "output": ["text"]},
            "capabilities": ["audio_transcription"]
        }),
    )
    .await?;
    let err_cloud_stt = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "bad-cloud-stt-inf".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "stt-cloud".into(),
                enabled: true,
                priority: Some(0),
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
        .expect_err("cloud STT-only model must be rejected on Inference route");
    assert!(err_cloud_stt.to_string().contains("ROUTE_PURPOSE_MISMATCH"));

    // 4. Switching an Inference route's purpose -> AudioSpeech without re-supplying targets clears thinking maps.
    register_output_model(
        &admin,
        &provider.id,
        "dual-model",
        json!({
            "modalities": {"input": ["text"], "output": ["text", "audio"]},
            "capabilities": ["infer", "audio_speech"],
            "reasoning_efforts": ["low", "medium", "high"]
        }),
    )
    .await?;
    let inf_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "switch-purpose".into(),
            display_name: None,
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "dual-model".into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: Some(TargetConfigMode::Custom),
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    assert!(!inf_route.supported_thinking_levels.is_empty());
    assert!(!inf_route.targets[0].thinking_level_map.is_empty());

    let switched = admin
        .update_model(
            &inf_route.model_id,
            UpdateRoute {
                purpose: Some(RoutePurpose::AudioSpeech),
                model_id: None,
                display_name: None,
                balance: None,
                is_enabled: None,
                targets: None,
                default_thinking_level: None,
                billing: None,
            },
        )
        .await?;
    assert_eq!(switched.purpose, Some(RoutePurpose::AudioSpeech));
    assert!(switched.supported_thinking_levels.is_empty());
    assert!(switched.targets[0].thinking_level_map.is_empty());

    Ok(())
}

#[tokio::test]
async fn polymorphic_audio_routes_bind_unbind_billing_and_blockers_roundtrip() -> anyhow::Result<()>
{
    use rust_decimal::Decimal;
    use stravia_core::pricing::{BillingConfig, CurrencyKind, PeakPricing, PeakWindow};
    use stravia_worker_contract::{
        DeploymentMode, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
        WorkerAdminState,
    };

    let (_dir, gateway, provider) = route_fixture_with_protocol("openai-compatible").await?;
    let admin = gateway.admin();

    // Register cloud TTS, STT, Image, and WebSearch provider models
    register_output_model(
        &admin,
        &provider.id,
        "cloud-tts",
        json!({
            "name": "Cloud TTS",
            "modalities": {"input": ["text"], "output": ["audio"]},
            "capabilities": ["audio_speech"]
        }),
    )
    .await?;
    register_output_model(
        &admin,
        &provider.id,
        "cloud-stt",
        json!({
            "name": "Cloud STT",
            "modalities": {"input": ["audio"], "output": ["text"]},
            "capabilities": ["audio_transcription"]
        }),
    )
    .await?;
    register_output_model(
        &admin,
        &provider.id,
        "cloud-img",
        json!({
            "name": "Cloud Image",
            "modalities": {"input": ["text"], "output": ["image"]}
        }),
    )
    .await?;

    // Create a worker + TTS & STT models
    let worker = gateway
        .storage
        .workers()
        .create_worker(stravia_worker::CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "audio-worker-1".into(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: Default::default(),
            cost_config_json: None,
        })
        .await?;
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker.id,
            &[
                stravia_worker::ReportedWorkerModel {
                    engine_id: "audiocpp".into(),
                    model_id: "kokoro-tts".into(),
                    install_state: ModelInstallState::Ready,
                    disk_bytes: 256_000_000,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                        supports_streaming: true,
                        ..Default::default()
                    },
                    source: None,
                    last_reported_at: 1_700_000_000_000,
                },
                stravia_worker::ReportedWorkerModel {
                    engine_id: "audiocpp".into(),
                    model_id: "whisper-stt".into(),
                    install_state: ModelInstallState::Ready,
                    disk_bytes: 512_000_000,
                    capabilities: ModelCapabilityMetadata {
                        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
                        supports_timestamps: true,
                        ..Default::default()
                    },
                    source: None,
                    last_reported_at: 1_700_000_000_000,
                },
            ],
            1_700_000_000_000,
        )
        .await?;

    // 1. Mixed audio_speech route with provider + worker in the same priority lane + max_queue_wait_ms + PerMillionCharacters billing
    let peak = PeakPricing {
        timezone: "UTC".into(),
        weekdays: vec![1, 2, 3, 4, 5],
        ranges: vec![PeakWindow {
            start: "09:00".into(),
            end: "18:00".into(),
        }],
        multiplier: Decimal::new(15, 1),
    };
    let mut worker_target = CreateTarget::worker(&worker.id, "audiocpp", "kokoro-tts");
    worker_target.priority = Some(10);
    worker_target.max_queue_wait_ms = Some(4_500);
    let mut provider_target = CreateTarget::provider(&provider.id, "cloud-tts");
    provider_target.priority = Some(10);

    let tts_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: "tts-hybrid".into(),
            display_name: Some("Hybrid TTS".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![provider_target.clone(), worker_target.clone()],
            default_thinking_level: None,
            billing: Some(BillingConfig::PerMillionCharacters {
                amount: Decimal::new(1500, 2),
                currency: CurrencyKind::Usd,
                peak: Some(peak.clone()),
            }),
        })
        .await?;
    assert_eq!(tts_route.purpose, Some(RoutePurpose::AudioSpeech));
    assert_eq!(tts_route.targets.len(), 2);
    assert_eq!(
        tts_route.billing,
        Some(BillingConfig::PerMillionCharacters {
            amount: Decimal::new(1500, 2),
            currency: CurrencyKind::Usd,
            peak: Some(peak.clone()),
        })
    );

    // Verify clean discriminated JSON serialization of TargetView
    let serialized = serde_json::to_value(&tts_route)?;
    let targets_json = serialized["targets"].as_array().expect("targets array");
    let prov_json = targets_json
        .iter()
        .find(|t| t["backend_kind"] == "provider")
        .expect("provider target");
    assert_eq!(prov_json["provider_id"], provider.id);
    assert_eq!(prov_json["model"], "cloud-tts");
    assert!(prov_json.get("worker_id").is_none());
    assert!(prov_json.get("engine_id").is_none());

    let work_json = targets_json
        .iter()
        .find(|t| t["backend_kind"] == "worker")
        .expect("worker target");
    assert_eq!(work_json["worker_id"], worker.id);
    assert_eq!(work_json["engine_id"], "audiocpp");
    assert_eq!(work_json["model"], "kokoro-tts");
    assert_eq!(work_json["max_queue_wait_ms"], 4_500);
    assert!(work_json.get("provider_id").is_none());

    // 2. Reject non-inference thinking_level_map on create & update
    let mut bad_thinking_target = CreateTarget::provider(&provider.id, "cloud-tts");
    bad_thinking_target.thinking_level_map = vec![stravia_core::thinking::ThinkingLevelMapping {
        level: ThinkingLevel::High,
        control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
        source: stravia_core::thinking::ThinkingMappingSource::Overridden,
    }];
    let thinking_err = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: "tts-bad-thinking".into(),
            display_name: None,
            balance: None,
            targets: vec![bad_thinking_target],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect_err("non-inference route must reject non-empty thinking_level_map");
    assert!(
        thinking_err
            .to_string()
            .contains("THINKING_MAP_NOT_SUPPORTED")
    );

    // 3. PerAudioMinute and PerImage billing round-trips
    let stt_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioTranscription,
            model_id: "stt-hybrid".into(),
            display_name: None,
            balance: None,
            targets: vec![
                CreateTarget::provider(&provider.id, "cloud-stt"),
                CreateTarget::worker(&worker.id, "audiocpp", "whisper-stt"),
            ],
            default_thinking_level: None,
            billing: Some(BillingConfig::PerAudioMinute {
                amount: Decimal::new(6, 3),
                currency: CurrencyKind::Usd,
                peak: Some(peak.clone()),
            }),
        })
        .await?;
    assert_eq!(
        stt_route.billing,
        Some(BillingConfig::PerAudioMinute {
            amount: Decimal::new(6, 3),
            currency: CurrencyKind::Usd,
            peak: Some(peak),
        })
    );

    let img_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::ImageGeneration,
            model_id: "img-billed".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget::provider(&provider.id, "cloud-img")],
            default_thinking_level: None,
            billing: Some(BillingConfig::PerImage {
                amount: Decimal::new(4, 2),
                currency: CurrencyKind::Usd,
                peak: None,
            }),
        })
        .await?;
    assert_eq!(
        img_route.billing,
        Some(BillingConfig::PerImage {
            amount: Decimal::new(4, 2),
            currency: CurrencyKind::Usd,
            peak: None,
        })
    );

    // 4. Worker one-click bind & unbind
    let worker_bind = |route_id| BindRouteInput::Worker {
        route_id,
        purpose: None,
        worker_id: worker.id.clone(),
        engine_id: "audiocpp".into(),
        model: "kokoro-tts".into(),
        priority: None,
        first_token_timeout_ms: None,
        target_retry_budget: None,
        target_cooldown_ms: None,
        max_queue_wait_ms: Some(3_000),
    };
    let bound_worker_route = admin.bind_route(worker_bind(None)).await?;
    assert_eq!(bound_worker_route.targets[0].priority, 0);
    assert_eq!(bound_worker_route.model_id, "kokoro-tts");
    assert_eq!(bound_worker_route.purpose, Some(RoutePurpose::AudioSpeech));
    assert_eq!(bound_worker_route.targets.len(), 1);
    assert_eq!(bound_worker_route.targets[0].max_queue_wait_ms, Some(3_000));

    // Also bind cloud provider into the same route
    let combined = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("kokoro-tts".into()),
            purpose: None,
            provider_id: provider.id.clone(),
            model: "cloud-tts".into(),
            priority: Some(5),
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(combined.targets.len(), 2);

    // Unbind worker target leaves provider target
    let after_unbind_worker = admin
        .unbind_route(UnbindRouteInput::Worker {
            route_id: "kokoro-tts".into(),
            worker_id: worker.id.clone(),
            engine_id: "audiocpp".into(),
            model: "kokoro-tts".into(),
        })
        .await?
        .expect("route remains with provider target");
    assert_eq!(after_unbind_worker.targets.len(), 1);
    assert!(after_unbind_worker.targets[0].provider_id().is_some());
    assert_eq!(after_unbind_worker.targets[0].priority, 5);
    let rebound = admin
        .bind_route(worker_bind(Some("kokoro-tts".into())))
        .await?;
    assert_eq!(
        rebound
            .targets
            .iter()
            .find(|t| t.provider_id().is_none())
            .unwrap()
            .priority,
        0
    );
    admin
        .unbind_route(UnbindRouteInput::Worker {
            route_id: "kokoro-tts".into(),
            worker_id: worker.id.clone(),
            engine_id: "audiocpp".into(),
            model: "kokoro-tts".into(),
        })
        .await?;

    // Unbind last provider target deletes route
    let after_unbind_last = admin
        .unbind_route(UnbindRouteInput::Provider {
            route_id: "kokoro-tts".into(),
            provider_id: provider.id.clone(),
            model: "cloud-tts".into(),
        })
        .await?;
    assert!(after_unbind_last.is_none());

    // 5. Target statuses for mixed route
    let statuses = admin.get_model_target_statuses("tts-hybrid").await?;
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().any(|s| matches!(
        s,
        RouteTargetStatus::Provider { provider_id, model, .. }
            if provider_id == &provider.id && model == "cloud-tts"
    )));
    assert!(statuses.iter().any(|s| matches!(
        s,
        RouteTargetStatus::Worker {
            worker_id,
            engine_id,
            model,
            worker_online: false,
            model_ready: true,
            active_queue_depth: 0,
            ..
        } if worker_id == &worker.id && engine_id == "audiocpp" && model == "kokoro-tts"
    )));

    // Generation discovery does not retain a Route reference.
    admin.delete_model("img-billed").await?;

    // Bind an inference route to media_understanding (image) and verify delete + purpose change return ResourceInUseError
    register_output_model(
        &admin,
        &provider.id,
        "vision-inf",
        json!({
            "name": "Vision Inf",
            "modalities": {"input": ["text", "image"], "output": ["text", "image"]},
            "reasoning_efforts": ["medium"]
        }),
    )
    .await?;
    let vision_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "vision-bound".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget::provider(&provider.id, "vision-inf")],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let img_def_id = stravia_runtime_contract::agent::AgentDefinitionId::new(
        stravia_media::MediaKind::Image.definition_id(),
    );
    let mut img_def = gateway
        .agent_definitions
        .get_current(&img_def_id)
        .await?
        .config;
    img_def.model_id = Some(vision_route.model_id.to_string());
    gateway
        .agent_definitions
        .patch_config(&img_def_id, img_def)
        .await?;

    let mu_purpose_err = admin
        .update_model(
            "vision-bound",
            UpdateRoute {
                purpose: Some(RoutePurpose::ImageGeneration),
                ..Default::default()
            },
        )
        .await
        .expect_err("changing purpose of media_understanding bound route must fail");
    let mu_in_use = mu_purpose_err
        .downcast_ref::<stravia_core::ResourceInUseError>()
        .expect("ResourceInUseError");
    assert_eq!(mu_in_use.blockers.len(), 1);
    assert_eq!(mu_in_use.blockers[0].kind, "media_understanding");
    assert_eq!(mu_in_use.blockers[0].id, "image");

    let mu_del_err = admin
        .delete_model("vision-bound")
        .await
        .expect_err("deleting media_understanding bound route must fail");
    let mu_del_in_use = mu_del_err
        .downcast_ref::<stravia_core::ResourceInUseError>()
        .expect("ResourceInUseError");
    assert_eq!(mu_del_in_use.blockers.len(), 1);
    assert_eq!(mu_del_in_use.blockers[0].kind, "media_understanding");

    // 级联删除前必须同时检查各平台绑定。STT 尚有启用的 Worker，不应阻塞。
    let audio = stravia_media::AudioUnderstandingConfig {
        stt_route_id: Some(stt_route.id.to_string()),
        ..Default::default()
    };
    let settings = gateway.storage.settings();
    let audio_key = stravia_core::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY;
    settings
        .set(audio_key, &serde_json::to_string(&audio)?)
        .await?;
    let err = admin
        .delete_provider(&provider.id)
        .await
        .expect_err("image binding blocks provider deletion");
    assert_eq!(
        err.downcast_ref::<ResourceInUseError>().unwrap().blockers,
        mu_del_in_use.blockers
    );

    // 旧配置也可能引用已不可用的外部搜索路由；不依赖当前插件仍可提供搜索。
    let search = gateway
        .storage
        .routes()
        .put(stravia_core::db::models::PutRoute {
            id: None,
            purpose: Some(RoutePurpose::WebSearch),
            model_id: "external-search".into(),
            display_name: None,
            selection_strategy: "traffic_equalization".into(),
            is_enabled: true,
            targets: Some(vec![CreateTarget::provider(&provider.id, "search")]),
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let mut config = admin.get_web_search_config().await?;
    config.backend = Some(stravia_web_search::WebSearchBackendDraft::External {
        route_id: Some(search.model_id.to_string()),
    });
    config.enabled = true;
    settings
        .set(
            stravia_web_search::WEB_SEARCH_CONFIG_KEY,
            &serde_json::to_string(&config)?,
        )
        .await?;
    let mut stt_targets = route_targets_for_update(&stt_route);
    for target in &mut stt_targets {
        target.enabled = target.worker_id.is_none();
    }
    admin
        .update_model(
            &stt_route.model_id,
            UpdateRoute {
                targets: Some(stt_targets),
                ..Default::default()
            },
        )
        .await?;
    let err = admin
        .delete_provider(&provider.id)
        .await
        .expect_err("all orphaned platform bindings must block");
    let mut kinds = err
        .downcast_ref::<ResourceInUseError>()
        .unwrap()
        .blockers
        .iter()
        .map(|b| b.kind.as_str())
        .collect::<Vec<_>>();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        [
            "media_understanding",
            "media_understanding_audio_stt",
            "web_search"
        ]
    );
    assert!(
        gateway
            .storage
            .providers()
            .get(&provider.id)
            .await?
            .is_some()
    );
    assert_eq!(admin.get_model(&stt_route.model_id).await?.targets.len(), 2);
    assert_eq!(admin.get_web_search_config().await?.backend, config.backend);
    assert_eq!(
        stravia_core::media::stt_bridge::load_audio_config(&gateway.storage)
            .await?
            .stt_route_id,
        audio.stt_route_id
    );

    Ok(())
}

#[tokio::test]
async fn legacy_non_inference_thinking_map_does_not_block_bind_unbind_or_copy() -> anyhow::Result<()>
{
    use stravia_core::db::models::RoutePurpose::ImageGeneration;

    let (_dir, gateway, provider_a) = route_fixture().await?;
    let admin = gateway.admin();
    let provider_b = admin
        .create_provider(CreateProvider {
            name: Some("Route Test Provider B".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:10".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;

    for provider_id in [&provider_a.id, &provider_b.id] {
        register_output_model(
            &admin,
            provider_id,
            "legacy-img",
            json!({"modalities": {"output": ["image"]}}),
        )
        .await?;
    }

    let legacy_map = generate_thinking_level_map(
        &stravia_core::provider_models::ProviderModelMetadata::bare("legacy-img"),
    );
    assert!(
        !legacy_map.is_empty(),
        "legacy fixture must carry non-empty thinking_level_map rows"
    );

    let seed_legacy = |provider_ids: &[&str]| {
        let legacy_map = legacy_map.clone();
        let targets = provider_ids
            .iter()
            .map(|pid| CreateTarget {
                provider_id: (*pid).to_owned(),
                worker_id: None,
                worker_engine_id: None,
                model: "legacy-img".into(),
                enabled: true,
                priority: Some(stravia_core::db::models::DEFAULT_TARGET_PRIORITY),
                first_token_timeout_ms: Some(90_000),
                target_retry_budget: Some(3),
                target_cooldown_ms: Some(45_000),
                max_queue_wait_ms: None,
                config_mode: Some(TargetConfigMode::Shared),
                thinking_level_map: legacy_map.clone(),
            })
            .collect();
        stravia_core::db::models::PutRoute {
            purpose: Some(ImageGeneration),
            id: None,
            model_id: "legacy-img".into(),
            display_name: Some("Legacy Image".into()),
            selection_strategy: "traffic_equalization".into(),
            is_enabled: true,
            targets: Some(targets),
            default_thinking_level: None,
            billing: None,
        }
    };

    // 1. Seed a legacy non-inference route with non-empty thinking_level_map, then OneClick bind provider_b.
    let seeded = gateway
        .storage
        .routes()
        .put(seed_legacy(&[&provider_a.id]))
        .await?;
    assert!(!seeded.targets[0].thinking_level_map.is_empty());

    let bound = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: None,
            provider_id: provider_b.id.clone(),
            model: "legacy-img".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(bound.purpose, Some(ImageGeneration));
    assert_eq!(bound.targets.len(), 2);
    assert!(
        bound
            .targets
            .iter()
            .all(|target| target.thinking_level_map.is_empty()),
        "non-inference bind must clear legacy thinking_level_map on existing and new targets"
    );
    let target_b = bound
        .targets
        .iter()
        .find(|target| {
            target
                .provider_id()
                .is_some_and(|id| id.as_str() == provider_b.id)
        })
        .expect("provider_b bound");
    assert_eq!(target_b.first_token_timeout_ms, 90_000);
    assert_eq!(target_b.target_retry_budget, 3);
    assert_eq!(target_b.target_cooldown_ms, 45_000);
    assert_eq!(target_b.config_mode, TargetConfigMode::Shared);

    // 2. Re-seed legacy thinking_level_map on both targets, then unbind provider_b.
    let mut dirty = seed_legacy(&[&provider_a.id, &provider_b.id]);
    dirty.id = Some(bound.id.clone());
    gateway.storage.routes().put(dirty).await?;

    let after_unbind = admin
        .unbind_route(UnbindRouteInput::Provider {
            route_id: "legacy-img".into(),
            provider_id: provider_b.id.clone(),
            model: "legacy-img".into(),
        })
        .await?
        .expect("remaining target keeps route");
    assert_eq!(after_unbind.targets.len(), 1);
    assert!(after_unbind.targets[0].thinking_level_map.is_empty());

    // 3. Re-seed legacy thinking_level_map on provider_a, then connect a fresh copy.
    let mut dirty_single = seed_legacy(&[&provider_a.id]);
    dirty_single.id = Some(bound.id);
    gateway.storage.routes().put(dirty_single).await?;

    admin
        .connect_provider_copy(
            &provider_a.id,
            uuid::Uuid::new_v4(),
            true,
            route_provider_input("Legacy copy", &provider_a.protocol),
            None,
        )
        .await?;
    let after_copy = admin.get_model("legacy-img").await?;
    assert_eq!(after_copy.targets.len(), 2);
    assert!(
        after_copy
            .targets
            .iter()
            .all(|target| target.thinking_level_map.is_empty())
    );

    Ok(())
}

#[tokio::test]
async fn bind_route_respects_explicit_purpose_for_multi_purpose_models() -> anyhow::Result<()> {
    use stravia_core::db::models::RoutePurpose::{AudioSpeech, ImageGeneration, Inference};

    let (_dir, gateway, provider_a) = route_fixture().await?;
    let admin = gateway.admin();
    let provider_b = admin
        .create_provider(CreateProvider {
            name: Some("Dual Purpose Provider B".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:11".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;

    for provider_id in [&provider_a.id, &provider_b.id] {
        register_output_model(
            &admin,
            provider_id,
            "gpt-dual",
            json!({"modalities": {"output": ["text", "image"]}}),
        )
        .await?;
    }

    // Explicit purpose overrides default first-eligible (Inference) when creating via OneClick.
    let created_image = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: Some(ImageGeneration),
            provider_id: provider_a.id.clone(),
            model: "gpt-dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(created_image.model_id, "gpt-dual");
    assert_eq!(created_image.purpose, Some(ImageGeneration));
    assert!(created_image.targets[0].thinking_level_map.is_empty());

    // Requesting a conflicting purpose against the existing route_id fails cleanly.
    let conflict = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: Some(Inference),
            provider_id: provider_b.id.clone(),
            model: "gpt-dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("binding with mismatched explicit purpose must fail");
    assert!(conflict.to_string().contains("ROUTE_PURPOSE_MISMATCH"));

    // Providing an explicit custom route_id + purpose creates a second route with that purpose.
    let created_inference = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("gpt-dual-inference".into()),
            purpose: Some(Inference),
            provider_id: provider_b.id.clone(),
            model: "gpt-dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(created_inference.model_id, "gpt-dual-inference");
    assert_eq!(created_inference.purpose, Some(Inference));
    assert!(!created_inference.targets[0].thinking_level_map.is_empty());

    // Binding provider_b into the existing image route with matching explicit purpose succeeds.
    let appended = admin
        .bind_route(BindRouteInput::Provider {
            route_id: None,
            purpose: Some(ImageGeneration),
            provider_id: provider_b.id.clone(),
            model: "gpt-dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await?;
    assert_eq!(appended.model_id, "gpt-dual");
    assert_eq!(appended.targets.len(), 2);

    // Unsupported explicit purpose is rejected.
    let unsupported = admin
        .bind_route(BindRouteInput::Provider {
            route_id: Some("gpt-dual-audio".into()),
            purpose: Some(AudioSpeech),
            provider_id: provider_a.id.clone(),
            model: "gpt-dual".into(),
            priority: None,
            first_token_timeout_ms: None,
            target_retry_budget: None,
            target_cooldown_ms: None,
        })
        .await
        .expect_err("unsupported explicit purpose must be rejected");
    assert!(unsupported.to_string().contains("ROUTE_PURPOSE_MISMATCH"));

    Ok(())
}

#[tokio::test]
async fn route_projection_clamps_max_output_to_context_window_and_preserves_source_metadata()
-> anyhow::Result<()> {
    use stravia_core::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState, SourceStamp,
        UpdateProviderModel,
    };

    let (_dir, gateway, provider) = route_fixture_with_protocol("open-responses").await?;
    let admin = gateway.admin();

    // 通过存储写入模拟上游同步数据（含单目标 output > context 脏数据），确保 source_metadata_json 原样保留
    for (model_id, limit) in [
        (
            "deepseek-v4.1-flash",
            json!({ "context": 1_000_000, "output": 393_216 }),
        ),
        (
            "gpt-6.3-astra",
            json!({ "context": 272_000, "output": 128_000 }),
        ),
        (
            "mid-target",
            json!({ "context": 512_000, "output": 262_144 }),
        ),
        (
            "near-limit",
            json!({ "context": 272_000, "output": 262_144 }),
        ),
        (
            "kimi-k2.7-code",
            json!({ "context": 262_000, "output": 262_144 }),
        ),
        ("no-ctx-target", json!({ "output": 128_000 })),
        (
            "disabled-tiny-ctx",
            json!({ "context": 16_384, "output": 500_000 }),
        ),
    ] {
        let metadata = ProviderModelMetadata::from_source_value(
            model_id,
            json!({
                "id": model_id,
                "name": model_id,
                "limit": limit,
                "modalities": { "input": ["text"], "output": ["text"] }
            }),
        )?;
        gateway
            .storage
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: provider.id.clone(),
                    model_id: model_id.into(),
                    source_kind: ProviderModelSourceKind::Discovered,
                    snapshot_state: SnapshotState::Imported {
                        source: SourceStamp::Discovery,
                        pinned: Default::default(),
                    },
                    source_metadata: Some(metadata.clone()),
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata,
                },
                None,
            )
            .await?;
    }

    // 1. 复现 lead 混配：1M/393216 + 272k/128k + 512k/262144 + 禁用小窗口目标
    let lead = admin
        .create_model(modality_route_input(
            "lead",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[
                ("deepseek-v4.1-flash", true),
                ("gpt-6.3-astra", true),
                ("mid-target", true),
                ("disabled-tiny-ctx", false),
            ],
        ))
        .await?;
    assert_eq!(lead.context_window, Some(272_000));
    assert_eq!(lead.max_output_tokens, Some(272_000));

    // 2. 单目标 ctx=272k, out=262144 与另一目标 ctx=1M, out=393216 混配：
    //    先单目标钳制后 max 得 393216，最终仍须按 route.context_window=272000 再钳制为 272000
    let mixed_near = admin
        .create_model(modality_route_input(
            "mixed-near",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("near-limit", true), ("deepseek-v4.1-flash", true)],
        ))
        .await?;
    assert_eq!(mixed_near.context_window, Some(272_000));
    assert_eq!(mixed_near.max_output_tokens, Some(272_000));

    // 3. 单目标自身 output > context（262000 / 262144）：投影为 262000，原始 source_metadata 保持 262144
    let kimi_route = admin
        .create_model(modality_route_input(
            "kimi-single",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("kimi-k2.7-code", true)],
        ))
        .await?;
    assert_eq!(kimi_route.context_window, Some(262_000));
    assert_eq!(kimi_route.max_output_tokens, Some(262_000));

    let stored_kimi = gateway
        .storage
        .provider_models()
        .get(&provider.id, "kimi-k2.7-code")
        .await?
        .expect("stored kimi");
    assert_eq!(stored_kimi.metadata.registered_output(), Some(262_144));
    assert_eq!(
        stored_kimi
            .source_metadata
            .as_ref()
            .and_then(|meta| meta.registered_output()),
        Some(262_144)
    );

    let caps = admin
        .get_model_capabilities(&provider.id, "kimi-k2.7-code")
        .await?;
    assert_eq!(caps.context_window, 262_000);
    assert_eq!(caps.max_output_tokens, Some(262_000));

    // 4. 有启用目标缺 context：route.context_window 为 None，各单目标已各自钳制后取 max，不捏造 route.context_window
    let partial_ctx = admin
        .create_model(modality_route_input(
            "partial-ctx",
            &provider.id,
            stravia_core::db::models::RoutePurpose::Inference,
            &[("kimi-k2.7-code", true), ("no-ctx-target", true)],
        ))
        .await?;
    assert_eq!(partial_ctx.context_window, None);
    assert_eq!(partial_ctx.max_output_tokens, Some(262_000));

    // 5. 手动新建与手动编辑 limit.output > limit.context 返回明确校验错误
    let create_err = register_output_model(
        &admin,
        &provider.id,
        "manual-invalid",
        json!({
            "limit": { "context": 64_000, "output": 128_000 },
            "modalities": { "input": ["text"], "output": ["text"] }
        }),
    )
    .await
    .expect_err("manual create with output > context must fail");
    assert!(
        create_err
            .to_string()
            .contains("PROVIDER_MODEL_INVALID_CHANGES"),
        "unexpected error: {create_err}"
    );

    let gpt_detail = admin
        .get_provider_model(&provider.id, "gpt-6.3-astra")
        .await?;
    let update_err = admin
        .update_provider_model(
            &provider.id,
            "gpt-6.3-astra",
            UpdateProviderModel {
                revision: gpt_detail.revision,
                changes: std::collections::BTreeMap::from([(
                    "limit.output".into(),
                    json!(300_000),
                )]),
            },
        )
        .await
        .expect_err("manual update with output > context must fail");
    assert!(
        update_err
            .to_string()
            .contains("PROVIDER_MODEL_INVALID_CHANGES"),
        "unexpected error: {update_err}"
    );

    Ok(())
}
