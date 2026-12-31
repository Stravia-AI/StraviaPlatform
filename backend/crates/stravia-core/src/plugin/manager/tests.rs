use std::collections::BTreeSet;
use std::sync::Arc;

#[cfg(feature = "bundled-vendors")]
use bytes::Bytes;
use serde_json::json;
use stravia_vendor_sdk::ProviderDescriptor;

use crate::Gateway;
use crate::plugin::types::{
    ConfirmPluginUpdate, PluginPreview, PluginSource, ProviderMetadata, ProviderPluginSource,
};

use super::catalog::{ProfilePackage, provider_metadata};
use super::impact::retired_channel_providers;
use super::{PluginCancellationStarted, VendorPlugins, recorded_descriptor};

#[cfg(feature = "bundled-vendors")]
#[tokio::test]
async fn bundled_vendor_reconciles_changed_bytes_and_preserves_local_override() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        update_source_url: Some("https://127.0.0.1:1".into()),
        ..Default::default()
    })
    .await?;
    let plugins = &gw.vendor_plugins;
    let vendor = "openai-codex";
    let bundled = plugins.store.get(vendor).await?.unwrap();
    assert_eq!(bundled.source, PluginSource::Builtin.as_str());
    assert!(plugins.acquire_package(vendor).is_ok());

    assert!(
        plugins
            .uninstall(&gw, vendor)
            .await
            .unwrap_err()
            .to_string()
            .contains("bundled vendor plugins cannot be uninstalled")
    );

    // 自定义段模拟同一版本的旧构建，组件行为与数据格式保持不变。
    let mut previous = plugins.bundled.plugins[vendor]
        .component_bytes()
        .await?
        .to_vec();
    previous.extend_from_slice(&[0, 2, 1, b'x']);
    let previous = Bytes::from(previous);
    let preview = plugins
        .preview(&gw, previous.clone(), PluginSource::Builtin, Some(vendor))
        .await?;
    plugins
        .confirm(
            &gw,
            ConfirmPluginUpdate {
                preview_id: preview.id,
                allow_data_discard: false,
            },
        )
        .await?;
    let old = plugins.store.get(vendor).await?.unwrap();
    assert_ne!(old.digest, bundled.digest);
    plugins.reconcile_bundled(&gw).await?;
    let updated = plugins.store.get(vendor).await?.unwrap();
    assert_eq!(updated.version, old.version);
    assert_eq!(updated.digest, bundled.digest);
    assert!(updated.revision > old.revision);
    plugins.reconcile_bundled(&gw).await?;
    assert_eq!(
        plugins.store.get(vendor).await?.unwrap().revision,
        updated.revision
    );

    let preview = plugins
        .preview(&gw, previous, PluginSource::Local, Some(vendor))
        .await?;
    plugins
        .confirm(
            &gw,
            ConfirmPluginUpdate {
                preview_id: preview.id,
                allow_data_discard: false,
            },
        )
        .await?;
    let manual = plugins.store.get(vendor).await?.unwrap();
    plugins.reconcile_bundled(&gw).await?;
    let retained = plugins.store.get(vendor).await?.unwrap();
    assert_eq!(retained.source, PluginSource::Local.as_str());
    assert_eq!(retained.digest, manual.digest);
    assert_eq!(retained.revision, manual.revision);
    // 即使被本地覆盖，随附插件仍禁止卸载到未安装状态。
    assert!(
        plugins
            .uninstall(&gw, vendor)
            .await
            .unwrap_err()
            .to_string()
            .contains("bundled vendor plugins cannot be uninstalled")
    );
    // 交互式恢复预览不留驻在 pending_update，避免取消弹窗后状态长期停留在 pending_update。
    let restore_preview = plugins.restore(&gw, vendor).await?;
    assert_eq!(restore_preview.target_source, PluginSource::Builtin);
    assert!(
        plugins
            .list(&gw)
            .await?
            .into_iter()
            .find(|item| item.vendor_id == vendor)
            .unwrap()
            .pending_update
            .is_none()
    );
    // 模拟升级前已卸载（直接删除 DB 行）：missing_bundled 仍须暴露恢复入口，重启可装回随附版本。
    plugins.store.uninstall(vendor, retained.revision).await?;
    plugins.entries.write().remove(vendor);
    let missing = plugins.missing_bundled().await;
    assert!(
        missing
            .iter()
            .any(|item| item.vendor_id == vendor && item.pending_update.is_none()),
        "missing bundled plugin must be exposed for recovery: {missing:?}"
    );
    plugins.reconcile_bundled(&gw).await?;
    assert!(plugins.missing_bundled().await.is_empty());
    let restored = plugins.store.get(vendor).await?.unwrap();
    assert_eq!(restored.source, PluginSource::Builtin.as_str());
    assert_eq!(restored.digest, bundled.digest);
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn builtin_upgrade_reconcile_persists_artifacts_without_missing_artifact_warn()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        update_source_url: Some("https://127.0.0.1:1".into()),
        ..Default::default()
    })
    .await?;
    let vendor = "base";
    let current = gw.vendor_plugins.store.get(vendor).await?.unwrap();
    // 模拟旧版本 builtin 安装记录（无本地 artifact，与升级前的 0.7.18 -> 0.7.19 现场一致）。
    let mut old_record = current.clone();
    old_record.version = "0.1.0".into();
    old_record.digest = "0".repeat(64);
    gw.vendor_plugins
        .store
        .install(&old_record, Some(current.revision), &[])
        .await?;

    // 同时写入一个陈旧孤立 .wasm 文件和一个临时 staging 文件，验证只清理孤立 .wasm。
    let artifacts_dir = directory.path().join("plugins").join("artifacts");
    std::fs::create_dir_all(&artifacts_dir)?;
    let stale_wasm = artifacts_dir.join(format!("{}.wasm", "a".repeat(64)));
    let staging_tmp = artifacts_dir.join(".install-active.tmp");
    std::fs::write(&stale_wasm, b"\0asm stale")?;
    std::fs::write(&staging_tmp, b"staging")?;

    // 重新 open：待升级的 builtin 不应打 "installed plugin artifact is unavailable" 告警。
    let store = gw.vendor_plugins.store.clone();
    let captured = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    struct WarnCapture(std::sync::Arc<parking_lot::Mutex<Vec<String>>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() <= tracing::Level::WARN {
                struct Msg(String);
                impl tracing::field::Visit for Msg {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "message" {
                            self.0 = format!("{value:?}");
                        }
                    }
                }
                let mut msg = Msg(String::new());
                event.record(&mut msg);
                self.0.lock().push(msg.0);
            }
        }
    }
    use tracing_subscriber::layer::SubscriberExt as _;
    let subscriber =
        tracing_subscriber::registry().with(WarnCapture(std::sync::Arc::clone(&captured)));
    let reopened = tracing::instrument::WithSubscriber::with_subscriber(
        VendorPlugins::open(
            store.clone(),
            directory.path().join("plugins"),
            None,
            Arc::clone(&gw.vendor_plugins.shapes),
        ),
        subscriber,
    )
    .await?;
    assert!(
        !captured
            .lock()
            .iter()
            .any(|msg| msg.contains("installed plugin artifact is unavailable")),
        "pending bundled builtin upgrade must not warn that old builtin artifact is unavailable; got {:?}",
        *captured.lock()
    );
    reopened.reconcile_bundled(&gw).await?;
    assert!(
        stale_wasm.exists(),
        "another running instance still holds artifact sources"
    );
    assert!(
        staging_tmp.exists(),
        "active .install-*.tmp staging files must not be deleted by pruning"
    );
    let installed = reopened.store.get(vendor).await?.unwrap();
    assert!(
        reopened
            .artifacts
            .as_ref()
            .unwrap()
            .is_available(&installed.digest)
            .await
    );
    drop(reopened);
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn vendor_sync_rechecks_loaded_install_on_every_admission() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        update_source_url: Some("https://127.0.0.1:1".into()),
        ..Default::default()
    })
    .await?;
    gw.stop_background_tasks_for_test().await;
    let vendor =
        crate::plugin::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1").await?;
    let plugins = &gw.vendor_plugins;
    let record = plugins.store.get(&vendor).await?.unwrap();
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert!(plugins.acquire_package(&vendor).is_ok());
    // 模拟另一实例卸载；即使本地组件已加载，下一次同步也必须立即撤销它。
    plugins.store.uninstall(&vendor, record.revision).await?;
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert!(plugins.acquire_package(&vendor).is_err());
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_vendor_sync_tracks_fallback_and_dedicated_installations() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let dir = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        update_source_url: Some("https://127.0.0.1:1".into()),
        ..Default::default()
    })
    .await?;
    gw.stop_background_tasks_for_test().await;
    let vendor =
        crate::plugin::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1").await?;
    let plugins = VendorPlugins::open(
        crate::plugin::store::PluginStore::pg18(db.pool().clone()),
        dir.path().join("plugins"),
        None,
        gw.vendor_plugins.shapes.clone(),
    )
    .await?;
    let store = &plugins.store;
    let base = gw.vendor_plugins.store.get("base").await?.unwrap();
    store.install(&base, None, &[]).await?;
    let mut stored = store.get("base").await?.unwrap();
    assert!(stored.is_fallback());
    stored.descriptor = r#"{"kind":"dedicated","nested":{"kind":"fallback"}}"#.into();
    assert!(!stored.is_fallback());
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert!(plugins.acquire_fallback_package().is_ok());
    assert!(plugins.acquire_package(&vendor).is_err());

    let mut dedicated = gw.vendor_plugins.store.get(&vendor).await?.unwrap();
    store.install(&dedicated, None, &[]).await?;
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert_eq!(plugins.acquire(&vendor)?.2, dedicated.data_epoch);
    let previous = dedicated.revision;
    dedicated.revision += 1;
    dedicated.data_epoch += 1;
    store.install(&dedicated, Some(previous), &[]).await?;
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert_eq!(plugins.acquire(&vendor)?.2, dedicated.data_epoch);
    store.uninstall(&vendor, dedicated.revision).await?;
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert!(plugins.acquire_package(&vendor).is_err());
    assert!(plugins.acquire_fallback_package().is_ok());
    store.uninstall("base", base.revision).await?;
    plugins.synchronize_vendor(&gw, &vendor).await?;
    assert!(plugins.acquire_fallback_package().is_err());
    gw.shutdown().await;
    db.cleanup().await
}

#[tokio::test]
async fn plugin_uninstall_stale_revision_after_cancellation() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await?;
    // 停止后台周期同步，防止在 store.uninstall 与 uninstall 之间把过期的本地 entries 清理掉。
    gw.stop_background_tasks_for_test().await;
    let vendor =
        crate::plugin::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1").await?;
    let plugins = &gw.vendor_plugins;
    let record = plugins.store.get(&vendor).await?.unwrap();
    // 模拟另一实例已经卸载；当前实例仍持有旧 revision。
    plugins.store.uninstall(&vendor, record.revision).await?;
    let error = plugins.uninstall(&gw, &vendor).await.unwrap_err();
    assert!(error.is::<PluginCancellationStarted>());
    assert!(matches!(
        error.downcast_ref::<crate::plugin::PluginStorageError>(),
        Some(crate::plugin::PluginStorageError::Changed)
    ));
    gw.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn channel_retirement_checks_actual_upgrade_and_rejects_stale_previews() -> anyhow::Result<()>
{
    use crate::db::models::CreateProviderRecord;
    let data = tempfile::tempdir()?;
    let gw = Gateway::new(crate::config::GatewayConfig {
        data_dir: data.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let vendor = "antigravity";
    crate::plugin::test_support::install_distributed_vendor(&gw, vendor).await?;
    let plugins = &gw.vendor_plugins;
    let record = plugins.store.get(vendor).await?.unwrap();
    let bytes = plugins
        .artifacts
        .as_ref()
        .unwrap()
        .read(&record.digest)
        .await?;
    // 模拟旧包的持久化描述符；不把历史二进制或任何凭据放进夹具。
    let mut old = recorded_descriptor(&record).unwrap();
    let mut removed = old.providers[0].channels[0].clone();
    removed.id = "business".into();
    old.providers[0].channels.push(removed);
    plugins
        .entries
        .write()
        .get_mut(vendor)
        .unwrap()
        .record
        .descriptor = serde_json::to_string(&old)?;
    let preview = || plugins.preview(&gw, bytes.clone(), PluginSource::Local, Some(vendor));
    let confirm = |preview: PluginPreview| {
        plugins.confirm(
            &gw,
            ConfirmPluginUpdate {
                preview_id: preview.id,
                allow_data_discard: true,
            },
        )
    };
    let create = |name: &str, profile: &str, channel: &str| {
        gw.storage.providers().create(CreateProviderRecord {
            name: name.into(),
            vendor: Some(profile.into()),
            channel: Some(channel.into()),
            protocol: "google-gemini".into(),
            base_url: "https://fixture.invalid".into(),
            preset_key: None,
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
    };
    let personal = create("personal", vendor, "oauth").await?;
    let ultra = create("ultra", vendor, "google-ai-ultra").await?;
    let other = create("unrelated", "other", "business").await?;
    let stale = preview().await?;
    assert!(stale.retired_channel_providers.is_empty());
    let team = create("team", vendor, "business").await?;
    assert!(
        confirm(stale)
            .await
            .unwrap_err()
            .to_string()
            .contains("review the update again")
    );
    let blocked = preview().await?;
    let reason = plugins.pending.lock().await[&blocked.id]
        .ensure_channels_available()
        .unwrap_err();
    assert_eq!(reason.code, "retired_channel_in_use");
    assert_eq!(reason.automatic_state(), "manual_required");
    let [entry] = blocked.retired_channel_providers.as_slice() else {
        panic!("expected only the retired connection")
    };
    assert_eq!(entry.id, team.id);
    assert!(
        confirm(blocked)
            .await
            .unwrap_err()
            .to_string()
            .contains("retired-channel")
    );
    assert_eq!(
        plugins.store.get(vendor).await?.unwrap().revision,
        record.revision
    );
    let before_delete = preview().await?;
    let providers = gw.storage.providers().list().await?;
    assert!(retired_channel_providers(Some(&old), &old, &providers).is_empty());
    let mut unrelated = old.clone();
    unrelated.vendor_id = "unrelated".into();
    unrelated.providers[0].channels.pop();
    assert!(retired_channel_providers(Some(&old), &unrelated, &providers).is_empty());
    plugins.uninstall(&gw, vendor).await?;
    assert!(confirm(before_delete).await.is_err());
    let reinstall = preview().await?;
    assert_eq!(reinstall.retired_channel_providers.len(), 1);
    assert_eq!(reinstall.retired_channel_providers[0].id, team.id);
    assert!(
        confirm(reinstall)
            .await
            .unwrap_err()
            .to_string()
            .contains("retired-channel")
    );
    gw.storage.providers().delete(&team.id).await?;
    let fresh = preview().await?;
    assert!(fresh.retired_channel_providers.is_empty());
    confirm(fresh).await?;
    for kept in [personal, ultra, other] {
        assert!(gw.storage.providers().get(&kept.id).await?.is_some());
    }
    gw.shutdown().await;
    Ok(())
}

fn profile(
    provider_id: &str,
    catalog_id: Option<&str>,
    display_name: &str,
    channels: &[&str],
) -> ProviderDescriptor {
    serde_json::from_value(json!({
        "provider_id": provider_id,
        "catalog_id": catalog_id,
        "display_name": display_name,
        "description": null,
        "channels": channels.iter().map(|id| json!({
            "id": id,
            "name": {"en-US": id},
            "description": null,
            "auth": null,
            "protocol": "openai-compatible",
            "default_base_url": null,
            "capabilities": ["infer"]
        })).collect::<Vec<_>>(),
        "capabilities": ["infer"],
        "config_groups": [],
        "config_fields": [],
        "network": {"base_url_field": null, "extra_origins": [], "field_origins": []},
        "data_compat": {
            "config_fields_format": 1,
            "private_state_format": 1,
            "credentials_format": 1,
            "model_metadata_format": 1
        }
    }))
    .expect("test profile")
}

fn package(id: &str, name: &str, profiles: Vec<ProviderDescriptor>) -> ProfilePackage {
    ProfilePackage {
        source: ProviderPluginSource {
            id: id.into(),
            name: name.into(),
        },
        profiles,
    }
}

fn base_openai() -> ProfilePackage {
    package(
        "base",
        "Stravia Base Providers",
        vec![profile("openai", Some("openai"), "OpenAI", &["default"])],
    )
}

/// `(plugin id, provider_id, display_name, channel ids)` per card.
type CardView<'a> = (&'a str, &'a str, &'a str, Vec<&'a str>);

fn view(cards: &[ProviderMetadata]) -> Vec<CardView<'_>> {
    cards
        .iter()
        .map(|card| {
            (
                card.plugin.id.as_str(),
                card.descriptor.provider_id.as_str(),
                card.descriptor.display_name.as_str(),
                card.descriptor
                    .channels
                    .iter()
                    .map(|channel| channel.id.as_str())
                    .collect(),
            )
        })
        .collect()
}

fn merge(
    base: Option<ProfilePackage>,
    external: Vec<ProfilePackage>,
    installed: &[&str],
    retired: &[&str],
) -> Vec<ProviderMetadata> {
    let installed: BTreeSet<&str> = installed.iter().copied().collect();
    let retired: BTreeSet<String> = retired.iter().map(|id| (*id).to_owned()).collect();
    provider_metadata(base, external, &installed, &retired)
}

#[test]
fn external_replaces_the_base_card_for_the_same_directory_channel_and_takes_its_name() {
    let external = package(
        "acme-openai",
        "Acme OpenAI",
        vec![profile(
            "acme-openai",
            Some("openai"),
            "Acme Gateway",
            &["default"],
        )],
    );
    let cards = merge(
        Some(base_openai()),
        vec![external],
        &["base", "acme-openai"],
        &[],
    );
    assert_eq!(
        view(&cards),
        [("acme-openai", "acme-openai", "OpenAI", vec!["default"])]
    );
    assert_eq!(cards[0].plugin.name, "Acme OpenAI");
    assert_eq!(cards[0].descriptor.catalog_id.as_deref(), Some("openai"));
}

#[test]
fn two_external_plugins_with_the_same_directory_channel_are_both_kept() {
    let first = package(
        "first",
        "First",
        vec![profile(
            "first",
            Some("openai"),
            "First OpenAI",
            &["default"],
        )],
    );
    let second = package(
        "second",
        "Second",
        vec![profile(
            "second",
            Some("openai"),
            "Second OpenAI",
            &["default"],
        )],
    );
    let cards = merge(
        Some(base_openai()),
        vec![second, first],
        &["base", "first", "second"],
        &[],
    );
    assert_eq!(
        view(&cards),
        [
            ("first", "first", "OpenAI", vec!["default"]),
            ("second", "second", "OpenAI", vec!["default"]),
        ]
    );
    assert_eq!(cards[0].plugin.name, "First");
    assert_eq!(cards[1].plugin.name, "Second");
}

#[test]
fn api_and_codex_channels_of_one_directory_identity_stay_separate() {
    let codex = package(
        "openai-codex",
        "OpenAI Codex",
        vec![profile(
            "openai-codex",
            Some("openai"),
            "OpenAI Codex",
            &["codex"],
        )],
    );
    let cards = merge(
        Some(base_openai()),
        vec![codex],
        &["base", "openai-codex"],
        &[],
    );
    assert_eq!(
        view(&cards),
        [
            ("base", "openai", "OpenAI", vec!["default"]),
            (
                "openai-codex",
                "openai-codex",
                "OpenAI Codex",
                vec!["codex"]
            ),
        ]
    );
}

#[test]
fn only_the_replaced_channel_leaves_a_multi_channel_base_card() {
    let base = package(
        "base",
        "Stravia Base Providers",
        vec![profile(
            "acme",
            Some("acme"),
            "Acme",
            &["default", "oauth", "enterprise"],
        )],
    );
    let external = package(
        "acme-oauth",
        "Acme OAuth",
        vec![profile(
            "acme-oauth",
            Some("acme"),
            "Acme Login",
            &["oauth"],
        )],
    );
    let cards = merge(Some(base), vec![external], &["base", "acme-oauth"], &[]);
    assert_eq!(
        view(&cards),
        [
            ("base", "acme", "Acme", vec!["default", "enterprise"]),
            ("acme-oauth", "acme-oauth", "Acme", vec!["oauth"]),
        ]
    );
}

#[test]
fn missing_catalog_id_falls_back_to_provider_id_on_both_sides() {
    let base = package(
        "base",
        "Base",
        vec![
            profile("plain", None, "Plain", &["default"]),
            profile("branded", Some("shared"), "Branded", &["default"]),
        ],
    );
    let by_provider_id = package(
        "plain-ext",
        "Plain Ext",
        vec![profile(
            "plain-ext",
            Some("plain"),
            "Plain Ext",
            &["default"],
        )],
    );
    // No catalog_id: its identity is `shared`, the same as `branded`'s
    // catalog_id, so it replaces that card.
    let into_catalog_id = package(
        "shared",
        "Shared",
        vec![profile("shared", None, "Shared", &["default"])],
    );
    let cards = merge(
        Some(base),
        vec![by_provider_id, into_catalog_id],
        &["base", "plain-ext", "shared"],
        &[],
    );
    assert_eq!(
        view(&cards),
        [
            ("plain-ext", "plain-ext", "Plain", vec!["default"]),
            ("shared", "shared", "Branded", vec!["default"]),
        ]
    );
}

#[test]
fn installed_package_id_takes_over_the_base_profile_even_when_unloaded() {
    let base = || {
        package(
            "base",
            "Base",
            vec![
                profile("deepseek", Some("deepseek"), "DeepSeek", &["default"]),
                profile("groq", Some("groq"), "Groq", &["default"]),
            ],
        )
    };
    // `deepseek` is installed but contributes no loaded package.
    let cards = merge(Some(base()), Vec::new(), &["base", "deepseek"], &[]);
    assert_eq!(view(&cards), [("base", "groq", "Groq", vec!["default"])]);

    // A loaded dedicated package whose channel does not match still takes
    // over the whole base profile and keeps its own name.
    let dedicated = package(
        "deepseek",
        "Dedicated DeepSeek",
        vec![profile(
            "deepseek",
            Some("deepseek"),
            "Dedicated Search",
            &["dedicated"],
        )],
    );
    let cards = merge(Some(base()), vec![dedicated], &["base", "deepseek"], &[]);
    assert_eq!(
        view(&cards),
        [
            (
                "deepseek",
                "deepseek",
                "Dedicated Search",
                vec!["dedicated"]
            ),
            ("base", "groq", "Groq", vec!["default"]),
        ]
    );
}

#[test]
fn retired_base_profiles_are_hidden_and_do_not_lend_their_name() {
    let base = package(
        "base",
        "Base",
        vec![
            profile("old", Some("old"), "Old Name", &["default"]),
            profile("fresh", Some("fresh"), "Fresh", &["default"]),
        ],
    );
    let external = package(
        "old-ext",
        "Old Ext",
        vec![profile("old-ext", Some("old"), "Old Ext", &["default"])],
    );
    let cards = merge(Some(base), vec![external], &["base", "old-ext"], &["old"]);
    assert_eq!(
        view(&cards),
        [
            ("base", "fresh", "Fresh", vec!["default"]),
            ("old-ext", "old-ext", "Old Ext", vec!["default"]),
        ]
    );
}

#[test]
fn removing_the_external_restores_the_untouched_base_card() {
    let external = package(
        "acme-openai",
        "Acme OpenAI",
        vec![profile(
            "acme-openai",
            Some("openai"),
            "Acme Gateway",
            &["default"],
        )],
    );
    let replaced = merge(
        Some(base_openai()),
        vec![external],
        &["base", "acme-openai"],
        &[],
    );
    assert!(
        replaced
            .iter()
            .all(|card| card.descriptor.provider_id != "openai")
    );

    let restored = merge(Some(base_openai()), Vec::new(), &["base"], &[]);
    assert_eq!(
        restored,
        [ProviderMetadata {
            descriptor: base_openai().profiles.remove(0),
            plugin: ProviderPluginSource {
                id: "base".into(),
                name: "Stravia Base Providers".into(),
            },
        }]
    );
}
