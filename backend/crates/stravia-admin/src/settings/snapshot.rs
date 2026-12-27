use super::{AdminService, Gateway, PublishError};
use anyhow::Context;
use serde_json::{Value, json};
use stravia_api_contract::web_output::{project_url, public_url};
use stravia_core::outbound_proxy;

/// 可交给管理客户端的快照，不包含代理和对象存储凭据。
pub struct SettingSnapshot {
    pub revision: u64,
    pub value: Value,
}

impl AdminService {
    pub async fn setting_snapshot(&self, key: &str) -> anyhow::Result<SettingSnapshot> {
        let revision = self.setting_revision(key).await?;
        let value = self
            .project_setting(key)
            .await
            .context(PublishError::Read)?;
        anyhow::ensure!(
            self.setting_revision(key).await? == revision,
            PublishError::Conflict
        );
        Ok(SettingSnapshot { revision, value })
    }

    async fn project_setting(&self, key: &str) -> anyhow::Result<Value> {
        if key == outbound_proxy::SETTINGS_KEY {
            let mut proxies = Vec::new();
            for entry in self.proxy_snapshot().await?.proxies {
                let original = url::Url::parse(entry.url.trim())?;
                let has_credentials =
                    !original.username().is_empty() || original.password().is_some();
                let url = public_url(&entry.url).context("invalid proxy")?;
                proxies.push(json!({
                    "id": entry.id,
                    "name": entry.name,
                    "url": url.as_str(),
                    "has_credentials": has_credentials,
                }));
            }
            return Ok(json!({"proxies": proxies}));
        }
        let raw = self.get_setting(key).await?;
        Ok(match key {
            "artifact_settings" => {
                let mut settings = Gateway::parse_artifact_settings(raw.as_deref())?;
                project_url(&mut settings.client_base_url);
                if let Some(url) = &mut settings.file_public_base_url {
                    project_url(url);
                }
                let bucket = settings.s3.take();
                let mut value = serde_json::to_value(settings)?;
                if let Some(mut bucket) = bucket {
                    project_url(&mut bucket.endpoint);
                    value["s3"] = json!({
                        "endpoint": bucket.endpoint, "region": bucket.region, "bucket": bucket.bucket,
                        "credentials_expires_at": bucket.credentials_expires_at,
                    });
                }
                value
            }
            "rpm_admission" => serde_json::from_str(raw.as_deref().unwrap_or_default())?,
            "log_retention_days" => json!(
                raw.map(|v| v.parse::<u32>())
                    .transpose()?
                    .unwrap_or_else(|| self.gw.retention().days())
            ),
            "reversible_redaction_enabled" => json!(raw.as_deref() == Some("true")),
            _ => json!(raw),
        })
    }

    /// 按客户端读到的修订号合并凭据，发布成功后只返回公开投影。
    pub async fn update_setting_snapshot(
        &self,
        key: &str,
        mut value: Value,
        expected: u64,
    ) -> anyhow::Result<SettingSnapshot> {
        anyhow::ensure!(
            self.setting_revision(key).await? == expected,
            PublishError::Conflict
        );
        match key {
            outbound_proxy::SETTINGS_KEY => {
                let previous = self.proxy_snapshot().await?;
                let proxies = value
                    .get_mut("proxies")
                    .and_then(Value::as_array_mut)
                    .context("missing proxies")?;
                for entry in proxies {
                    let proxy = entry.as_object_mut().context("invalid proxy")?;
                    match proxy.remove("keep_credentials") {
                        Some(Value::Bool(true)) => {
                            let id = entry["id"].as_str().context("missing proxy id")?;
                            let old = previous.find(id).context("proxy missing")?;
                            let public = public_url(&old.url).context(PublishError::Read)?;
                            anyhow::ensure!(
                                Some(public.as_str()) == entry["url"].as_str(),
                                "proxy changed"
                            );
                            entry["url"] = json!(old.url);
                        }
                        None | Some(Value::Bool(false)) => (),
                        _ => anyhow::bail!("invalid keep_credentials"),
                    }
                }
            }
            "artifact_settings" => {
                anyhow::ensure!(value.is_object(), "invalid artifact settings");
                if !value["s3"].is_null() && value["s3"]["secret_access_key"].is_null() {
                    self.restore_bucket(&mut value["s3"]).await?;
                }
            }
            _ => (),
        }
        let raw = match value {
            Value::String(v) => v,
            v => v.to_string(),
        };
        self.compare_setting(key, &raw, expected).await?;
        self.setting_snapshot(key)
            .await
            .map_err(|_| PublishError::Committed.into())
    }

    async fn restore_bucket(&self, bucket: &mut Value) -> anyhow::Result<()> {
        let mut previous = Gateway::parse_artifact_settings(
            self.get_setting("artifact_settings").await?.as_deref(),
        )?;
        let old = previous.s3.as_mut().context("missing credentials")?;
        // 用原凭据校验未净化的输入。仅对存储原文做安全投影，不能抹掉输入中的非法部分。
        let submitted = bucket
            .get("endpoint")
            .and_then(Value::as_str)
            .context("missing endpoint")?;
        let original = std::mem::replace(&mut old.endpoint, submitted.to_owned());
        previous.validate()?;
        let old = previous.s3.context("missing credentials")?;
        let mut projected = original.clone();
        project_url(&mut projected);
        anyhow::ensure!(
            (old.endpoint == original || projected == old.endpoint)
                && bucket["bucket"] == old.bucket
                && bucket["region"] == old.region
                && bucket["session_token"].is_null()
                && bucket["access_key_id"].is_null(),
            "bucket changed"
        );
        bucket["endpoint"] = Value::String(original);
        bucket["access_key_id"] = Value::String(old.access_key_id);
        bucket["secret_access_key"] = Value::String(old.secret_access_key);
        bucket["session_token"] = old.session_token.into();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GatewayAdminExt;
    use stravia_core::config::GatewayConfig;

    #[tokio::test]
    async fn bucket_snapshot_rejects_partial_credentials_and_destination_changes()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .await?;
        let admin = gateway.admin();
        let key = "artifact_settings";
        let mut initial = admin.setting_snapshot(key).await?.value;
        initial["client_base_url"] = json!("http://127.0.0.1:1234");
        initial["s3"] = json!({
            "endpoint": "https://OBJECTS.example:443", "region": "local", "bucket": "private",
            "access_key_id": "fixture", "secret_access_key": "fixture", "session_token": "fixture"
        });
        let saved = admin.update_setting_snapshot(key, initial, 0).await?;
        assert_eq!(
            saved.value["s3"],
            json!({
                "endpoint": "https://objects.example", "region": "local", "bucket": "private",
                "credentials_expires_at": null
            })
        );
        for field in ["access_key_id", "session_token", "bucket", "region"] {
            let mut changed = saved.value.clone();
            changed["s3"][field] = json!("changed");
            assert!(
                admin
                    .update_setting_snapshot(key, changed, saved.revision)
                    .await
                    .is_err()
            );
        }
        let next = admin
            .update_setting_snapshot(key, saved.value.clone(), saved.revision)
            .await?;
        assert_eq!(next.value, saved.value);
        gateway.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn proxy_snapshot_only_restores_credentials_for_the_same_destination()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .await?;
        let admin = gateway.admin();
        let key = outbound_proxy::SETTINGS_KEY;
        let mut url = url::Url::parse("http://localhost:8080/")?;
        url.set_username("fixture").unwrap();
        let initial = json!({"proxies":[{"id":"first","name":"local","url":url.as_str()}]});
        let SettingSnapshot {
            revision,
            mut value,
        } = admin.update_setting_snapshot(key, initial, 0).await?;
        let entry = &mut value["proxies"][0];
        assert_eq!(entry["url"], "http://localhost:8080/");
        assert_eq!(
            entry.as_object_mut().unwrap().remove("has_credentials"),
            Some(json!(true))
        );
        entry["keep_credentials"] = json!(true);
        let mut changed = value.clone();
        changed["proxies"][0]["url"] = json!("http://localhost:8081/");
        assert!(
            admin
                .update_setting_snapshot(key, changed, revision)
                .await
                .is_err()
        );
        let saved = admin
            .update_setting_snapshot(key, value.clone(), revision)
            .await?;
        assert_eq!(saved.value["proxies"][0]["has_credentials"], true);
        assert!(matches!(
            admin
                .update_setting_snapshot(key, value, revision)
                .await
                .err()
                .and_then(|e| e.downcast().ok()),
            Some(PublishError::Conflict)
        ));
        gateway.shutdown().await;
        Ok(())
    }
}
