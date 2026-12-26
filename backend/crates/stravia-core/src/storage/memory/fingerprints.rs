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
    async fn save(&self, mut row: FingerprintRow) -> anyhow::Result<Option<FingerprintRow>> {
        let models = self.provider_models.read().await;
        anyhow::ensure!(
            models
                .iter()
                .any(|m| m.provider_id == row.provider_id && m.model_id == row.model_id),
            "unknown provider model"
        );
        let mut rows = self.fingerprints.write().await;
        let key = (row.provider_id.clone(), row.model_id.clone());
        if rows.get(&key).map_or(0, |r| r.revision) != row.revision {
            return Ok(None);
        }
        row.revision += 1;
        rows.insert(key, row.clone());
        Ok(Some(row))
    }
}
