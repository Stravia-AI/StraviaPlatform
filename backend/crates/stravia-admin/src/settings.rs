use super::*;
use anyhow::Context;
use stravia_runtime_contract::SettingsStore;

mod snapshot;
pub use snapshot::SettingSnapshot;

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("Configuration storage unavailable")]
    Read,
    #[error("Configuration changed")]
    Conflict,
    #[error("Configuration committed")]
    Committed,
    #[error("Configuration commit unknown")]
    Unknown,
}

pub async fn revision(store: &dyn SettingsStore, key: &str) -> anyhow::Result<u64> {
    Ok(store
        .get(key)
        .await
        .context(PublishError::Read)?
        .map(|raw| raw.parse())
        .transpose()
        .context(PublishError::Read)?
        .unwrap_or_default())
}

pub(crate) async fn publish(
    store: &dyn SettingsStore,
    key: &str,
    expected: u64,
    changes: &[(&str, &str)],
) -> anyhow::Result<()> {
    let next = expected.checked_add(1).context("revision overflow")?;
    let prior = (expected != 0).then(|| expected.to_string());
    if !store
        .publish_revision(key, prior.as_deref(), &next.to_string(), changes)
        .await
        .context(PublishError::Unknown)?
    {
        return Err(PublishError::Conflict.into());
    }
    Ok(())
}

// 删除代理和选用代理以同一修订号为事务前置条件。校验后任一方发布都会让另一方 CAS 失败。
fn revision_key(key: &str) -> String {
    if key == stravia_core::rpm::SETTINGS_KEY {
        return stravia_core::rpm::RpmConfig::revision_key();
    }
    let domain = if key == stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY {
        stravia_core::outbound_proxy::SETTINGS_KEY
    } else {
        key
    };
    format!("setting_revision:{domain}")
}

pub use stravia_api_contract::public_setting_key as public_key;

fn reject_removed_proxy_setting(key: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !matches!(
            key,
            "proxy_enabled"
                | "proxy_url"
                | "proxy_bypass"
                | "proxy_force_http1"
                | "update_use_proxy"
        ),
        "removed proxy setting; use outbound_proxy or update_proxy_mode instead"
    );
    Ok(())
}

fn reject_managed_or_reserved_setting(key: &str) -> anyhow::Result<()> {
    if key == "vendor_plugin_auto_update" {
        anyhow::bail!("removed setting; set auto_update on the plugin source instead");
    }
    if key == "vendor_plugin_auto_update_revision"
        || key.starts_with("vendor_plugin_auto_update_status:")
        || key.starts_with(crate::account_preferences::KEY_PREFIX)
        || key == "artifact_upload_signing_key"
        || key == stravia_core::public_tools::CLI_HISTORY_CURSOR_KEY_SETTING
        || key == stravia_worker::INSTANCE_ID_KEY
        || key == stravia_worker::WORKER_HUB_CREDENTIALS_KEY_SETTING
    {
        anyhow::bail!("reserved internal setting");
    }
    if key == stravia_worker::WORKER_HUB_CREDENTIALS_KEY {
        anyhow::bail!("worker_hub_credentials is managed through the worker hub credentials API");
    }
    if key == stravia_worker::WORKER_DOWNLOAD_SETTINGS_KEY {
        anyhow::bail!(
            "worker_download_settings is managed through the worker download settings API"
        );
    }
    if key == stravia_core::storage::CUSTOM_CURRENCY_SETTING_KEY {
        anyhow::bail!("custom_currency is managed through the currency API");
    }
    if key == stravia_core::platform_llm::SETTINGS_KEY {
        anyhow::bail!("platform_llm_config is managed through the platform LLM API");
    }
    if key == crate::updates::UPDATE_CHANNEL_KEY {
        anyhow::bail!("product_update_channel is managed through the updates API");
    }
    reject_removed_proxy_setting(key)?;
    if key == stravia_credential_protection::policy::DISABLED_RULES_KEY {
        anyhow::bail!("{key} is managed through the credential rules API");
    }
    if key == "history_recall_enabled" {
        anyhow::bail!("removed setting; configure history recall on the API key instead");
    }
    anyhow::ensure!(public_key(key), "reserved internal setting");
    Ok(())
}

impl AdminService {
    async fn proxy_snapshot(
        &self,
    ) -> anyhow::Result<stravia_core::outbound_proxy::OutboundProxySettings> {
        let raw = self
            .gw
            .storage
            .settings()
            .get_authoritative(stravia_core::outbound_proxy::SETTINGS_KEY)
            .await
            .context(PublishError::Read)?;
        stravia_core::outbound_proxy::OutboundProxySettings::from_setting(raw.as_deref())
            .context(PublishError::Read)
    }

    /// 读取完整配置，可能含凭据。面向管理客户端的读取请使用 `setting_snapshot`。
    pub async fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        reject_managed_or_reserved_setting(key)?;
        if key == stravia_core::outbound_proxy::SETTINGS_KEY {
            let config = self.proxy_snapshot().await?;
            return Ok(Some(serde_json::to_string(&config)?));
        }
        if key == stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY {
            return Ok(Some(
                stravia_core::outbound_proxy::update_proxy_mode(self.gw.storage.settings())
                    .await
                    .context(PublishError::Read)?
                    .as_str()
                    .to_owned(),
            ));
        }
        let value = self
            .gw
            .storage
            .settings()
            .get_authoritative(key)
            .await
            .context(PublishError::Read)?;
        if key == stravia_core::Gateway::PLATFORM_TOOL_DISPLAY_SETTING_KEY {
            let display = value
                .as_deref()
                .map(str::trim)
                .and_then(stravia_runtime_contract::hook::PlatformToolDisplay::parse)
                .unwrap_or_default();
            return Ok(Some(display.as_str().to_owned()));
        }
        if key == stravia_core::rpm::SETTINGS_KEY {
            let config = stravia_core::rpm::RpmConfig::from_setting(value.as_deref())
                .context(PublishError::Read)?;
            return Ok(Some(serde_json::to_string(&config)?));
        }
        if key == "artifact_settings" {
            return value
                .map(|value| {
                    let settings = stravia_core::Gateway::parse_artifact_settings(Some(&value))
                        .context(PublishError::Read)?;
                    Ok(serde_json::to_string(&settings)?)
                })
                .transpose();
        }
        Ok(value)
    }

    /// Validate and save a public instance setting, rejecting reserved keys.
    /// Clearing the artifact client address disables temporary uploads and client relay links.
    pub async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        reject_managed_or_reserved_setting(key)?;
        let expected = self.setting_revision(key).await?;
        self.compare_setting(key, value, expected).await
    }
    pub async fn setting_revision(&self, key: &str) -> anyhow::Result<u64> {
        reject_managed_or_reserved_setting(key)?;
        revision(self.gw.storage.settings(), &revision_key(key)).await
    }
    pub async fn compare_setting(
        &self,
        key: &str,
        value: &str,
        expected: u64,
    ) -> anyhow::Result<()> {
        reject_managed_or_reserved_setting(key)?;
        let rev_key = revision_key(key);
        let save = async |data: &str| {
            publish(
                self.gw.storage.settings(),
                &rev_key,
                expected,
                &[(key, data)],
            )
            .await
        };
        if key == stravia_core::outbound_proxy::SETTINGS_KEY {
            let mut config =
                stravia_core::outbound_proxy::OutboundProxySettings::from_setting(Some(value))?;
            config.normalize();
            config.validate()?;

            let previous = self.proxy_snapshot().await?;
            let next_ids: std::collections::HashSet<&str> = config
                .proxies
                .iter()
                .map(|entry| entry.id.as_str())
                .collect();
            let removed: Vec<&stravia_core::outbound_proxy::OutboundProxyEntry> = previous
                .proxies
                .iter()
                .filter(|entry| !next_ids.contains(entry.id.as_str()))
                .collect();
            if !removed.is_empty() {
                let providers = self
                    .gw
                    .storage
                    .providers()
                    .list()
                    .await
                    .context(PublishError::Read)?;
                let web_providers = match self.gw.storage.web_providers() {
                    Some(store) => store.list().await.context(PublishError::Read)?,
                    None => Vec::new(),
                };
                let web_access_settings = match self.gw.storage.web_providers() {
                    Some(store) => store.load_settings().await.context(PublishError::Read)?,
                    None => Default::default(),
                };
                let update_mode =
                    stravia_core::outbound_proxy::update_proxy_mode(self.gw.storage.settings())
                        .await
                        .context(PublishError::Read)?;
                for entry in removed {
                    let mut consumers = Vec::new();
                    for provider in &providers {
                        if provider.proxy_mode == entry.id {
                            consumers.push(provider.name.clone());
                        }
                    }
                    for wp in &web_providers {
                        if wp.proxy_mode == entry.id {
                            consumers.push(wp.name.clone());
                        }
                    }
                    if web_access_settings.fetch_proxy_mode == entry.id {
                        consumers.push("Web Fetch".to_owned());
                    }
                    if update_mode.proxy_id() == Some(entry.id.as_str()) {
                        consumers.push("Product Updates".to_owned());
                    }
                    if !consumers.is_empty() {
                        if self.setting_revision(key).await? != expected {
                            return Err(PublishError::Conflict.into());
                        }
                        anyhow::bail!(
                            "Cannot delete proxy \"{}\": currently used by {}",
                            entry.display_name(),
                            consumers.join(", ")
                        );
                    }
                }
            }

            return save(&serde_json::to_string(&config)?).await;
        }
        if key == stravia_core::outbound_proxy::UPDATE_PROXY_MODE_KEY {
            let selection = stravia_core::outbound_proxy::ProxySelection::parse(value)?;
            if let Some(proxy_id) = selection.proxy_id() {
                let proxies = self.proxy_snapshot().await?;
                if self.setting_revision(key).await? != expected {
                    return Err(PublishError::Conflict.into());
                }
                anyhow::ensure!(
                    proxies.find(proxy_id).is_some(),
                    "selected outbound proxy does not exist"
                );
            }
            return save(selection.as_str()).await;
        }
        if key == stravia_core::rpm::SETTINGS_KEY {
            let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
            let config = stravia_core::rpm::RpmConfig::from_setting(Some(value))?;
            save(&serde_json::to_string(&config)?).await?;
            self.gw.rpm_admission.apply_capacity_config(config);
            stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
                .await
                .context(PublishError::Committed)?;
            return Ok(());
        }
        if key == "artifact_settings" {
            // Serialize the persisted configuration and the live backend cutover together.
            static SAVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let _save = SAVE.lock().await;
            let settings: stravia_core::agent::artifact::ArtifactSettings =
                serde_json::from_str(value)?;
            // 允许清空地址以停止临时上传。首次设置和依赖下载链接的生成请求仍须提供地址。
            settings.validate()?;
            let store = self
                .gw
                .artifact_store()
                .ok_or_else(|| anyhow::anyhow!("artifact storage unavailable"))?;
            save(&serde_json::to_string(&settings)?).await?;
            store
                .configure(&settings)
                .await
                .context(PublishError::Committed)?;
            return Ok(());
        }
        if key == stravia_core::Gateway::PLATFORM_TOOL_DISPLAY_SETTING_KEY {
            let Some(display) =
                stravia_runtime_contract::hook::PlatformToolDisplay::parse(value.trim())
            else {
                anyhow::bail!("platform_tool_display must be auto or off");
            };
            return save(display.as_str()).await;
        }
        if key == "reversible_redaction_enabled" && !matches!(value, "true" | "false") {
            anyhow::bail!("reversible_redaction_enabled must be true or false");
        }
        let retention_days =
            if key == "log_retention_days" {
                Some(value.parse::<u32>().map_err(|_| {
                    anyhow::anyhow!("log_retention_days must be a positive integer")
                })?)
            } else {
                None
            };
        if let Some(days) = retention_days {
            anyhow::ensure!(
                days >= stravia_core::history_retention::MIN_RETENTION_DAYS,
                "log_retention_days must be at least {}",
                stravia_core::history_retention::MIN_RETENTION_DAYS
            );
        }
        save(value).await?;
        if let Some(days) = retention_days {
            self.gw.retention().set_days(days);
            self.gw
                .observation
                .apply_retention_change()
                .await
                .context(PublishError::Committed)?;
            self.gw
                .sweep_history()
                .await
                .context(PublishError::Committed)?;
        }
        Ok(())
    }

    pub fn describe_system_proxy(&self) -> stravia_core::outbound_proxy::SystemProxySummary {
        let mut summary =
            stravia_core::outbound_proxy::describe_system_proxy(self.gw.config.system_proxy_source);
        if let Some(url) = &mut summary.detected_url {
            stravia_api_contract::web_output::project_url(url);
        }
        summary
    }

    pub async fn probe_outbound_proxy(
        &self,
        request: stravia_core::outbound_proxy::ProxyIpProbeRequest,
    ) -> anyhow::Result<stravia_core::outbound_proxy::ProxyIpProbeResult> {
        let resolved = if let Some(url) = request
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            stravia_core::outbound_proxy::validate_proxy_url(url)?;
            stravia_core::outbound_proxy::ResolvedOutboundProxy::Explicit {
                url: url.to_owned(),
                force_http1: false,
            }
        } else {
            let mode = request
                .proxy_mode
                .as_deref()
                .unwrap_or(stravia_core::outbound_proxy::PROXY_MODE_SYSTEM);
            use stravia_core::outbound_proxy::{ProxySelection, ResolvedOutboundProxy};
            let selection = ProxySelection::parse(mode)?;
            let settings = match selection {
                ProxySelection::Proxy(_) => self.proxy_snapshot().await?,
                _ => Default::default(),
            };
            ResolvedOutboundProxy::resolve(
                &selection,
                &settings,
                self.gw.config.system_proxy_source,
            )?
        };
        stravia_core::outbound_proxy::probe_proxy_ai_ips(&resolved).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::GatewayAdminExt;
    use stravia_core::config::GatewayConfig;
    use stravia_core::db::models::{
        CreateProvider, ProviderCredentialInput, ProviderSourceInput, UpdateProvider,
    };
    use stravia_core::gateway::Gateway;
    use stravia_core::outbound_proxy::{
        OutboundProxyEntry, OutboundProxySettings, PROXY_MODE_NONE, PROXY_MODE_SYSTEM,
        SETTINGS_KEY, UPDATE_PROXY_MODE_KEY,
    };
    use stravia_core::storage::MemoryStorage;

    #[tokio::test]
    async fn deleting_referenced_proxy_is_rejected_until_consumers_switch() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: dir.path().to_path_buf(),
                catalog_base_url: None,
                ..Default::default()
            },
            Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
        )
        .await?;
        let admin = gateway.admin();

        let two_proxies = serde_json::to_string(&OutboundProxySettings {
            proxies: vec![
                OutboundProxyEntry {
                    id: "us-1".into(),
                    name: "US Residential".into(),
                    url: "http://127.0.0.1:8080".into(),
                },
                OutboundProxyEntry {
                    id: "jp-1".into(),
                    name: "JP Node".into(),
                    url: "socks5h://127.0.0.1:1080".into(),
                },
            ],
        })?;
        admin.set_setting(SETTINGS_KEY, &two_proxies).await?;

        let provider = admin
            .create_provider(CreateProvider {
                name: Some("OpenAI Primary".into()),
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
                proxy_mode: "us-1".into(),
            })
            .await?;

        admin.set_setting(UPDATE_PROXY_MODE_KEY, "us-1").await?;
        assert!(admin.set_setting("update_use_proxy", "true").await.is_err());
        assert!(
            admin
                .set_setting(UPDATE_PROXY_MODE_KEY, "nonexistent")
                .await
                .is_err()
        );

        let only_jp = serde_json::to_string(&OutboundProxySettings {
            proxies: vec![OutboundProxyEntry {
                id: "jp-1".into(),
                name: "JP Node".into(),
                url: "socks5h://127.0.0.1:1080".into(),
            }],
        })?;
        let err = admin
            .set_setting(SETTINGS_KEY, &only_jp)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("US Residential"), "error was: {err}");
        assert!(err.contains("OpenAI Primary"), "error was: {err}");
        assert!(err.contains("Product Updates"), "error was: {err}");

        admin
            .update_provider(
                &provider.id,
                UpdateProvider {
                    proxy_mode: Some(PROXY_MODE_SYSTEM.into()),
                    ..Default::default()
                },
            )
            .await?;
        admin
            .set_setting(UPDATE_PROXY_MODE_KEY, PROXY_MODE_NONE)
            .await?;
        admin.set_setting(SETTINGS_KEY, &only_jp).await?;

        gateway.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn artifact_settings_drop_legacy_upload_switch_and_allow_clearing_address()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .await?;
        let admin = gateway.admin();
        let legacy =
            r#"{"client_base_url":"https://client.example","upload_prompt_injection":true}"#;
        gateway
            .storage
            .settings()
            .set("artifact_settings", legacy)
            .await?;
        let current = async || -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::from_str(
                &admin.get_setting("artifact_settings").await?.unwrap(),
            )?)
        };
        let settings = current().await?;
        assert_eq!(settings["client_base_url"], "https://client.example");
        assert!(settings.get("upload_prompt_injection").is_none());
        admin
            .set_setting(
                "artifact_settings",
                r#"{"client_base_url":"","upload_prompt_injection":true}"#,
            )
            .await?;
        let cleared = current().await?;
        assert_eq!(cleared["client_base_url"], "");
        assert!(cleared.get("upload_prompt_injection").is_none());
        assert!(
            admin
                .set_setting(
                    "artifact_settings",
                    r#"{"client_base_url":"file:///local"}"#
                )
                .await
                .is_err()
        );
        gateway.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn product_update_cache_is_private_and_immutable_when_disabled() -> anyhow::Result<()> {
        for enabled in [false, true] {
            let dir = tempfile::tempdir()?;
            let gateway = Gateway::from_storage(
                GatewayConfig {
                    data_dir: dir.path().to_owned(),
                    product_updates_enabled: enabled,
                    ..Default::default()
                },
                Arc::new(MemoryStorage::new(vec![], vec![], vec![])),
            )
            .await?;
            let admin = gateway.admin();
            let settings = gateway.storage.settings();
            for (key, cached) in [
                (
                    "product_update_state",
                    r#"{"available_update":{"release_url":"https://example.invalid/release","manifest_url":"https://example.invalid/manifest"}}"#,
                ),
                ("product_update_skipped_version", "9.9.9"),
            ] {
                settings.set(key, cached).await?;
                assert!(admin.get_setting(key).await.is_err());
                assert!(admin.set_setting(key, "").await.is_err());
                assert_eq!(settings.get(key).await?.as_deref(), Some(cached));
            }
            gateway.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn admin_settings_api_blocks_reserved_and_managed_worker_keys() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let gateway = Gateway::from_storage(
            config,
            Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
        )
        .await?;
        let admin = gateway.admin();

        for key in [
            stravia_core::public_tools::CLI_HISTORY_CURSOR_KEY_SETTING,
            stravia_worker::INSTANCE_ID_KEY,
            stravia_worker::WORKER_HUB_CREDENTIALS_KEY,
            stravia_worker::WORKER_HUB_CREDENTIALS_KEY_SETTING,
            "web_search_config",
            "media_generation_config",
            "media-generation",
            "platform_llm_config",
            "custom_currency",
            "account_preferences:user",
            "setting_revision:outbound_proxy",
            "product_update_revision",
            stravia_core::media_generation::config::SETTINGS_KEY,
            stravia_worker::WORKER_DOWNLOAD_SETTINGS_KEY,
        ] {
            assert!(
                admin.get_setting(key).await.is_err(),
                "get_setting({key}) must be rejected"
            );
            assert!(
                admin.set_setting(key, "override").await.is_err(),
                "set_setting({key}) must be rejected"
            );
        }

        gateway.shutdown().await;
        Ok(())
    }
}
