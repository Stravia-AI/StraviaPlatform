use async_trait::async_trait;

use super::{Domain, Domains, RuntimeConfig};
use crate::storage::traits::SettingsStore;

#[async_trait]
impl SettingsStore for RuntimeConfig {
    async fn get_authoritative(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.source.settings().get_authoritative(key).await
    }
    async fn publish_revision(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        changes: &[(&str, &str)],
    ) -> anyhow::Result<bool> {
        let mutation = self.projection.begin_domains(Domains::SETTINGS);
        let result = self
            .source
            .settings()
            .publish_revision(key, expected, value, changes)
            .await;
        mutation.finish();
        result
    }

    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> anyhow::Result<bool> {
        let mutation = self.projection.begin_domains(Domains::SETTINGS);
        let result = self
            .source
            .settings()
            .compare_and_set(key, expected, value, companion)
            .await;
        mutation.finish();
        result
    }

    async fn get_or_insert(&self, key: &str, value: &str) -> anyhow::Result<String> {
        let mutation = self.projection.begin_domains(Domains::SETTINGS);
        let result = self.source.settings().get_or_insert(key, value).await;
        mutation.finish();
        result
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        // Only global metadata written through SettingsStore belongs here. In particular,
        // artifact settings can carry credentials and redaction policy must stay authoritative.
        if !matches!(
            key,
            crate::outbound_proxy::SETTINGS_KEY
                | crate::Gateway::PLATFORM_TOOL_DISPLAY_SETTING_KEY
                | stravia_web_search::WEB_SEARCH_CONFIG_KEY
                | crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY
                | crate::media_generation::config::SETTINGS_KEY
        ) {
            return self.source.settings().get(key).await;
        }
        self.read(
            Domain::Settings,
            |values| values.settings.get(key).cloned(),
            |values, value| {
                // Audio prompts can be arbitrarily large; the limit only affects residency.
                const MAX_SETTING_BYTES: usize = 16 * 1024;
                if value
                    .as_ref()
                    .is_none_or(|raw| raw.len() <= MAX_SETTING_BYTES)
                {
                    values.settings.insert(key.to_owned(), value);
                }
            },
            || self.source.settings().get(key),
        )
        .await
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let mutation = self.projection.begin_domains(Domains::SETTINGS);
        let result = self.source.settings().set(key, value).await;
        mutation.finish();
        result
    }
}
