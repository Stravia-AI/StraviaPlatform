use super::*;
use stravia_core::storage::ProviderStore;

const MAX_PROVIDERS: usize = 256;

#[derive(Default)]
pub(super) struct ResetBaselines(Mutex<HashMap<String, Slot>>);

struct Slot {
    generation: Arc<()>,
    expires: Instant,
    fallback: Option<(String, ProviderAllowanceSnapshot)>,
}

impl ResetBaselines {
    /// 在预读之前取得当前代次。登出、换绑和淘汰都移除整个槽位；异步返回只更新原槽位。
    pub(super) async fn begin(&self, id: &str) -> Arc<()> {
        let mut slots = self.0.lock().await;
        let now = Instant::now();
        slots.retain(|_, slot| slot.expires > now);
        if let Some(slot) = slots.get(id) {
            return slot.generation.clone();
        }
        if slots.len() >= MAX_PROVIDERS
            && let Some(oldest) = slots
                .iter()
                .min_by_key(|(_, slot)| slot.expires)
                .map(|(key, _)| key.clone())
        {
            slots.remove(&oldest);
        }
        let generation = Arc::new(());
        slots.insert(
            id.to_owned(),
            Slot {
                generation: generation.clone(),
                expires: now + SNAPSHOT_RETENTION,
                fallback: None,
            },
        );
        generation
    }

    pub(super) async fn forget(&self, id: &str) {
        self.0.lock().await.remove(id);
    }

    pub(super) async fn preflight(
        &self,
        generation: &Arc<()>,
        store: &AllowanceSampleStore,
        identity: &str,
        snapshot: &ProviderAllowanceSnapshot,
    ) {
        let provider_id = &snapshot.provider_id;
        let saved = store
            .record_snapshot_at(identity, snapshot, chrono::Utc::now().timestamp_millis())
            .await
            .is_ok();
        let mut slots = self.0.lock().await;
        let Some(slot) = slots
            .get_mut(provider_id)
            .filter(|slot| Arc::ptr_eq(&slot.generation, generation))
        else {
            return;
        };
        if saved {
            slots.remove(provider_id);
        } else {
            tracing::warn!(%provider_id, outcome = "memory_baseline", "allowance reset preflight sample unavailable");
            slot.expires = Instant::now() + SNAPSHOT_RETENTION;
            slot.fallback = Some((identity.to_owned(), snapshot.clone()));
        }
    }

    async fn take(&self, id: &str, identity: &str) -> Option<ProviderAllowanceSnapshot> {
        let mut slots = self.0.lock().await;
        let now = Instant::now();
        slots.retain(|_, slot| slot.expires > now);
        let (scope, snapshot) = slots.remove(id)?.fallback?;
        (scope == identity).then_some(snapshot)
    }
}

pub(super) struct ModelRecovery<'a> {
    pub gateway: Option<&'a stravia_core::Gateway>,
    pub providers: &'a dyn ProviderStore,
    pub samples: &'a AllowanceSampleStore,
    pub identity: &'a str,
    pub version: ProviderCredentialVersion,
    pub connection_id: Option<&'a str>,
}

impl ModelRecovery<'_> {
    /// 先比较旧读数，再提交最新样本。未提交或清除失败都不重放这次恢复证据。
    pub(super) async fn apply(
        &self,
        resets: &ResetBaselines,
        previous: Option<&ProviderAllowanceSnapshot>,
        current: &ProviderAllowanceSnapshot,
        fetch_started_at: i64,
    ) {
        let provider_id = &current.provider_id;
        let reset = resets.take(provider_id, self.identity).await;
        let increased = if let Some(old) = reset
            .as_ref()
            .or_else(|| previous.filter(|s| s.fetched_at.is_some()))
        {
            allowance_increased(old, current)
        } else {
            let since = chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(SAMPLE_RETENTION_MILLIS);
            match self.samples.latest_snapshot(provider_id, since).await {
                Ok(samples) => increased_since_samples(self.identity, current, &samples),
                Err(_) => {
                    tracing::warn!(%provider_id, "model allowance recovery baseline unavailable");
                    false
                }
            }
        };
        if self
            .samples
            .record_snapshot_at(
                self.identity,
                current,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .is_err()
        {
            tracing::warn!(%provider_id, "provider allowance sample write failed");
            return;
        }
        if increased {
            match self
                .providers
                .resume_model_allowance_suspensions(
                    provider_id,
                    self.version,
                    self.connection_id,
                    fetch_started_at,
                )
                .await
            {
                Ok(true) => {
                    if let Some(gw) = self.gateway {
                        gw.notify_allowance_suspension_changed(provider_id, None);
                    }
                    tracing::info!(%provider_id, fetch_started_at, "resumed models after allowance increase")
                }
                Ok(false) => {
                    tracing::debug!(%provider_id, "no matching model allowance suspension")
                }
                Err(_) => tracing::warn!(%provider_id, "model allowance recovery failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn allowance_reset_slots_are_bounded_and_expire() {
        let state = ResetBaselines::default();
        for i in 0..=MAX_PROVIDERS {
            state.begin(&i.to_string()).await;
        }
        let mut slots = state.0.lock().await;
        assert_eq!(slots.len(), MAX_PROVIDERS);
        let id = slots.keys().next().unwrap().clone();
        slots.get_mut(&id).unwrap().expires = Instant::now();
        drop(slots);
        state.take("other", "scope").await;
        assert!(!state.0.lock().await.contains_key(&id));
    }

    #[tokio::test]
    async fn allowance_forgotten_preflight_cannot_restore_a_baseline_after_logout_or_rebind() {
        let state = ResetBaselines::default();
        let snapshot = super::super::tests::cached_snapshot(ProviderAllowanceStatus::Fresh);
        let id = &snapshot.provider_id;
        let old = state.begin(id).await;
        // 无 schema 的隔离数据库使预读落盘失败，走进程内回退路径。
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let samples = AllowanceSampleStore::sqlite(pool);
        state.forget(id).await;
        let new = state.begin(id).await;
        state.preflight(&new, &samples, "new", &snapshot).await;
        state.preflight(&old, &samples, "old", &snapshot).await;
        assert!(state.take(id, "new").await.is_some());
        state.preflight(&old, &samples, "old", &snapshot).await;
        assert!(state.take(id, "old").await.is_none());
    }
}
