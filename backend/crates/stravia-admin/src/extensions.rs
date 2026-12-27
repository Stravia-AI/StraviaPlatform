use super::*;

#[cfg(test)]
#[tokio::test]
async fn plugin_catalog_targets_follow_installation_and_removal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = Gateway::new(stravia_core::config::GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let admin = gw.admin();
    assert!(
        admin
            .plugin_source_ids()
            .await?
            .iter()
            .any(|id| id == stravia_core::plugin::marketplace::OFFICIAL_SOURCE_ID)
    );
    let vendor =
        stravia_core::plugin::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1")
            .await?;
    assert!(admin.vendor_plugin_ids().await?.contains(&vendor));
    admin.uninstall_vendor_plugin(&vendor).await?;
    assert!(!admin.vendor_plugin_ids().await?.contains(&vendor));
    Ok(())
}

impl AdminService {
    /// CLI 受限目录按实际来源与安装目标逐项授权，不把 ID 列表返回给调用方。
    pub async fn plugin_source_ids(&self) -> anyhow::Result<Vec<String>> {
        Ok(self
            .gw
            .marketplace
            .list_sources()
            .await
            .map_err(|_| anyhow::anyhow!("Plugin source list unavailable"))?
            .into_iter()
            .map(|source| source.id)
            .collect())
    }

    pub async fn vendor_plugin_ids(&self) -> anyhow::Result<Vec<String>> {
        self.gw.vendor_plugins.management_target_ids().await
    }

    pub async fn list_vendor_plugins(
        &self,
    ) -> anyhow::Result<Vec<stravia_core::plugin::PluginSummary>> {
        self.gw.vendor_plugins.synchronize(&self.gw).await?;
        self.gw.vendor_plugins.list(&self.gw).await
    }

    pub async fn preview_vendor_plugin(
        &self,
        component: Vec<u8>,
    ) -> anyhow::Result<stravia_core::plugin::PluginPreview> {
        let op = self
            .gw
            .start_platform_op("plugin_lifecycle", None, Some("preview".into()));
        let result = self
            .gw
            .vendor_plugins
            .preview(
                &self.gw,
                component.into(),
                stravia_core::plugin::PluginSource::Local,
                None,
            )
            .await
            .map_err(|error| match error.downcast_ref::<stravia_vendor_runtime::LoadError>() {
                Some(stravia_vendor_runtime::LoadError::IncompatibleAbi { .. }) => AdminErrorKind::Invalid.error(
                    "VENDOR_PLUGIN_INCOMPATIBLE_ABI",
                    "This plugin is incompatible with Stravia. Import a compatible rebuilt plugin.",
                    serde_json::json!({}),
                ),
                Some(stravia_vendor_runtime::LoadError::RequiresNewerHost { .. }) => AdminErrorKind::Invalid.error(
                    "VENDOR_PLUGIN_REQUIRES_NEWER_HOST",
                    "This plugin requires a newer version of Stravia. Upgrade Stravia and try again.",
                    serde_json::json!({}),
                ),
                _ => error,
            });
        match &result {
            Ok(_) => op.finish_ok().await,
            Err(_) => {
                op.finish_error(
                    "plugin_preview_failed",
                    "Plugin operation failed.",
                    None,
                    false,
                )
                .await;
            }
        }
        result
    }

    pub async fn preview_vendor_plugin_import(
        &self,
        component: Vec<u8>,
        compressed: bool,
    ) -> anyhow::Result<stravia_core::plugin::PluginPreview> {
        let component = if compressed {
            tokio::task::spawn_blocking(move || {
                stravia_core::plugin::distribution::decode_component(&component, None)
            })
            .await??
        } else {
            component
        };
        self.preview_vendor_plugin(component).await
    }

    pub async fn confirm_vendor_plugin(
        &self,
        input: stravia_core::plugin::ConfirmPluginUpdate,
    ) -> anyhow::Result<stravia_core::plugin::PluginSummary> {
        let op = self
            .gw
            .start_platform_op("plugin_lifecycle", None, Some("confirm".into()));
        let result = self.gw.vendor_plugins.confirm(&self.gw, input).await;
        match &result {
            Ok(summary) => {
                op.set_vendor_context(Some(summary.vendor_id.clone()), None, None);
                op.finish_ok().await;
                self.trigger_vendor_allowance_refreshes_background(&summary.vendor_id)
                    .await;
            }
            Err(_) => {
                op.finish_error(
                    "plugin_confirm_failed",
                    "Plugin operation failed.",
                    None,
                    false,
                )
                .await;
            }
        }
        result
    }

    pub async fn preview_builtin_vendor_plugin(
        &self,
        vendor_id: &str,
    ) -> anyhow::Result<stravia_core::plugin::PluginPreview> {
        let op =
            self.gw
                .start_platform_op("plugin_lifecycle", None, Some("restore_builtin".into()));
        let result = self.gw.vendor_plugins.restore(&self.gw, vendor_id).await;
        match &result {
            Ok(_) => op.finish_ok().await,
            Err(_) => {
                op.finish_error(
                    "plugin_restore_failed",
                    "Plugin operation failed.",
                    None,
                    false,
                )
                .await;
            }
        }
        result
    }

    /// 卸载指定 Vendor 的非随附专属插件，即使当前组件无法加载也可执行。
    ///
    /// 取消并排空该 Vendor 的活动调用与认证会话，移除安装记录，但保留连接、
    /// 凭据、路由、历史、插件私有数据和产物文件。空 ID、`base`、任何当前程序
    /// 随附的插件、未安装的插件，以及任务排空或存储失败均返回错误；取消不能保证
    /// 上游停止执行或计费。
    pub async fn uninstall_vendor_plugin(&self, vendor_id: &str) -> anyhow::Result<()> {
        let op = self
            .gw
            .start_platform_op("plugin_lifecycle", None, Some("uninstall".into()));
        let result = self.gw.vendor_plugins.uninstall(&self.gw, vendor_id).await;
        match &result {
            Ok(()) => op.finish_ok().await,
            Err(_) => {
                op.finish_error(
                    "plugin_uninstall_failed",
                    "Plugin operation failed.",
                    None,
                    false,
                )
                .await;
            }
        }
        result
    }

    /// 返回当前已安装且可加载的 Provider profile；未知或不可用的 supplier 返回错误。
    pub fn vendor_metadata(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<stravia_vendor_sdk::ProviderDescriptor> {
        self.gw.vendor_plugins.descriptor(provider_id)
    }

    /// 完整有效描述符及实际来源，供已有连接读取配置；不应用选择器的目录替代规则。
    pub async fn list_vendor_metadata(
        &self,
    ) -> anyhow::Result<Vec<stravia_core::plugin::ProviderMetadata>> {
        Ok(self.gw.vendor_plugins.provider_metadata(false))
    }

    /// 新建连接的可选入口；外部仅替代 base 的同目录、同 channel 卡片。
    pub async fn list_selectable_vendor_metadata(
        &self,
    ) -> anyhow::Result<Vec<stravia_core::plugin::ProviderMetadata>> {
        Ok(self.gw.vendor_plugins.provider_metadata(true))
    }

    /// Runtime inventory: loaded Vendor Components plus the protocol codec
    /// endpoints registered in this process. Only executable runtime entries
    /// are exposed as management metadata.
    pub async fn list_loaded_extensions(&self) -> anyhow::Result<Vec<Value>> {
        let mut extensions = Vec::new();
        for plugin in self.gw.vendor_plugins.list(&self.gw).await? {
            extensions.push(serde_json::json!({
                "id": plugin.vendor_id,
                "capability": "vendor_plugin",
                "version": plugin.version,
                "source": plugin.source,
                "status": plugin.status,
            }));
        }
        for endpoint in stravia_protocol_codec::registry::ProtocolRegistry::global().endpoints() {
            extensions.push(serde_json::json!({
                "id": endpoint.to_string(),
                "capability": "protocol_endpoint",
            }));
        }
        extensions.sort_by(|left, right| {
            left.get("id")
                .and_then(Value::as_str)
                .cmp(&right.get("id").and_then(Value::as_str))
        });
        Ok(extensions)
    }
}
