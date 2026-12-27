use async_trait::async_trait;

pub type SettingsResult<T> = anyhow::Result<T>;

#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn get(&self, key: &str) -> SettingsResult<Option<String>>;
    async fn set(&self, key: &str, value: &str) -> SettingsResult<()>;
    /// Atomically replace a matching value (`None` expects absence) and optionally
    /// set or delete a distinct companion key. A mismatch returns false and writes
    /// neither key; storage failures abort the transaction and return an error.
    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> SettingsResult<bool>;
    /// 管理端组装修订快照时不得拼接本实例缓存和其他实例发布的新修订号。
    async fn get_authoritative(&self, key: &str) -> SettingsResult<Option<String>> {
        self.get(key).await
    }
    /// 按修订号原子发布多项设置，冲突不落任何字段。
    async fn publish_revision(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        changes: &[(&str, &str)],
    ) -> SettingsResult<bool>;
    /// Atomically preserve an existing setting or insert and return the supplied value.
    async fn get_or_insert(&self, key: &str, value: &str) -> SettingsResult<String>;
    /// Atomically increment an unsigned integer setting and return the new value.
    async fn increment_u64(&self, key: &str) -> SettingsResult<u64> {
        let current = self
            .get(key)
            .await?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let next = current + 1;
        self.set(key, &next.to_string()).await?;
        Ok(next)
    }
}
