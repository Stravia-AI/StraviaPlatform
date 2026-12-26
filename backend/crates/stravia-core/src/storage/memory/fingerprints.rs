use super::MemoryStorage;
use crate::storage::fingerprints::{FingerprintRow, FingerprintStore};

#[async_trait::async_trait]
impl FingerprintStore for MemoryStorage {
    async fn list(&self, provider: &str) -> anyhow::Result<Vec<FingerprintRow>> {
        Ok(self
            .fingerprints
            .read()
            .await
            .values()
            .filter(|r| r.provider_id == provider)
            .cloned()
            .collect())
    }
    async fn get(&self, provider: &str, model: &str) -> anyhow::Result<Option<FingerprintRow>> {
        Ok(self
            .fingerprints
            .read()
            .await
            .get(&(provider.into(), model.into()))
            .cloned())
    }
    async fn save(&self, row: FingerprintRow) -> anyhow::Result<Option<FingerprintRow>> {
        self.write_fingerprint(row, false).await
    }
    async fn save_result(&self, row: FingerprintRow) -> anyhow::Result<()> {
        self.write_fingerprint(row, true).await?;
        Ok(())
    }
}

impl MemoryStorage {
    async fn write_fingerprint(
        &self,
        row: FingerprintRow,
        result_only: bool,
    ) -> anyhow::Result<Option<FingerprintRow>> {
        let models = self.provider_models.read().await;
        anyhow::ensure!(
            models
                .iter()
                .any(|m| m.provider_id == row.provider_id && m.model_id == row.model_id),
            "unknown provider model"
        );
        let mut rows = self.fingerprints.write().await;
        let key = (row.provider_id.clone(), row.model_id.clone());
        if !result_only && rows.get(&key).map_or(0, |r| r.revision) != row.revision {
            return Ok(None);
        }
        let previous = rows
            .remove(&key)
            .unwrap_or_else(|| crate::fingerprint::fresh(&row.provider_id, &row.model_id));
        let updated_at_unix_ms = row.updated_at_unix_ms;
        let (config, mut saved) = if result_only {
            (previous, row)
        } else {
            (row, previous)
        };
        saved.target_mode = config.target_mode;
        saved.manual_target_id = config.manual_target_id;
        saved.top_k = config.top_k;
        saved.min_confidence = config.min_confidence;
        saved.reasoning_effort = config.reasoning_effort;
        saved.revision = config.revision + i64::from(!result_only);
        saved.updated_at_unix_ms = updated_at_unix_ms;
        rows.insert(key, saved.clone());
        Ok(Some(saved))
    }
}
