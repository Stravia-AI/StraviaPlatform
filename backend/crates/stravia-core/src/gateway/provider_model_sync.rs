use super::*;
use crate::provider_models::{
    ModelChangeSource, ProviderModelSyncFailure, ProviderModelSyncSummary,
};
use futures::{StreamExt, stream};
use tokio::sync::watch;

const FIRST_MODEL_SYNC_DELAY: Duration = Duration::from_secs(15);
const MAX_PARALLEL_SYNCS: usize = 4;

async fn sync_batch<T, F, Fut>(providers: Vec<T>, sync: F)
where
    F: Fn(T) -> Fut,
    Fut: Future<Output = ()>,
{
    stream::iter(providers)
        .for_each_concurrent(MAX_PARALLEL_SYNCS, |provider| {
            let sync = &sync;
            async move {
                tokio::time::sleep(Duration::from_millis(rand::random_range(100..=750))).await;
                sync(provider).await;
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn scheduled_sync_staggers_and_bounds_every_batch() {
    let start = tokio::time::Instant::now();
    let active = std::cell::Cell::new(0);
    let seen = std::cell::RefCell::new(Vec::new());
    let active = &active;
    let seen_ref = &seen;
    sync_batch((0..13).collect(), |id| async move {
        assert!(start.elapsed() >= Duration::from_millis(100));
        active.set(active.get() + 1);
        assert!(active.get() <= 4);
        seen_ref.borrow_mut().push(id);
        tokio::time::sleep(Duration::from_secs(1)).await;
        active.set(active.get() - 1);
    })
    .await;
    let mut seen = seen.into_inner();
    seen.sort();
    assert_eq!(seen, (0..13).collect::<Vec<_>>());
}

type SharedResult = Result<ProviderModelSyncSummary, Arc<anyhow::Error>>;
#[derive(Default)]
pub struct ProviderModelSyncRuntime {
    flights: Mutex<HashMap<String, watch::Receiver<Option<SharedResult>>>>,
}
impl ProviderModelSyncRuntime {
    pub fn in_progress(&self, id: &str) -> bool {
        self.flights.lock().contains_key(id)
    }
}

struct SyncFlight {
    runtime: Arc<ProviderModelSyncRuntime>,
    provider_id: String,
}

impl Drop for SyncFlight {
    fn drop(&mut self) {
        self.runtime.flights.lock().remove(&self.provider_id);
    }
}

#[derive(Debug)]
struct SharedSyncError(Arc<anyhow::Error>);
impl std::fmt::Display for SharedSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}
impl std::error::Error for SharedSyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

// anyhow 的 context 不会通过普通 Error::source 自动恢复为可下转的标记。
fn shared_sync_error(error: Arc<anyhow::Error>) -> anyhow::Error {
    use crate::admin_seam::OperationCommitted;
    let committed = error.is::<OperationCommitted>();
    let failure = error.downcast_ref::<ProviderModelSyncFailure>().cloned();
    let shared = anyhow::Error::new(SharedSyncError(error));
    let shared = match failure {
        Some(failure) => shared.context(failure),
        None => shared,
    };
    if committed {
        shared.context(OperationCommitted)
    } else {
        shared
    }
}

#[test]
fn shared_sync_preserves_committed_failures() {
    use crate::admin_seam::OperationCommitted;
    for error in [
        anyhow::Error::new(std::io::Error::other("storage")),
        anyhow::anyhow!("cache"),
    ] {
        let shared = Arc::new(error.context(OperationCommitted));
        for _ in 0..2 {
            assert!(shared_sync_error(shared.clone()).is::<OperationCommitted>());
        }
    }
    assert!(!shared_sync_error(Arc::new(anyhow::anyhow!("not saved"))).is::<OperationCommitted>());
}

impl Gateway {
    pub async fn sync_provider_inventory(
        &self,
        provider_id: &str,
        source: ModelChangeSource,
    ) -> anyhow::Result<ProviderModelSyncSummary> {
        anyhow::ensure!(
            !self.lifecycle.cancellation.is_cancelled(),
            "Gateway is shutting down"
        );
        let mut receiver = {
            let mut flights = self.provider_model_sync.flights.lock();
            if let Some(receiver) = flights.get(provider_id) {
                receiver.clone()
            } else {
                let (sender, receiver) = watch::channel(None);
                flights.insert(provider_id.to_owned(), receiver.clone());
                let gw = self.background_clone();
                let flight = SyncFlight {
                    runtime: Arc::clone(&self.provider_model_sync),
                    provider_id: provider_id.to_owned(),
                };
                self.lifecycle.spawn(async move {
                    let result = gw
                        .admin_runtime()
                        .sync_provider_models(&gw, &flight.provider_id, source)
                        .await
                        .map_err(Arc::new);
                    sender.send_replace(Some(result));
                    drop(flight);
                });
                receiver
            }
        };
        loop {
            if let Some(result) = receiver.borrow().clone() {
                return result.map_err(shared_sync_error);
            }
            receiver
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("Model synchronization interrupted by shutdown"))?;
        }
    }

    pub fn provider_model_pause_reason(
        &self,
        provider: &db::models::Provider,
        automatic: bool,
    ) -> Option<String> {
        let reason = if !automatic {
            Some("Automatic synchronization is disabled")
        } else if !provider.is_enabled {
            Some("Provider is disabled")
        } else if provider.credential_invalid() {
            Some("Provider credentials are invalid")
        } else {
            let descriptor = provider
                .vendor
                .as_deref()
                .and_then(|vendor| self.vendor_plugins.descriptor(vendor).ok());
            match descriptor {
                None => Some("Provider plugin is unavailable"),
                Some(descriptor) => {
                    let channel = provider
                        .channel
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .unwrap_or("default");
                    if descriptor.channels.iter().any(|entry| {
                        entry.id == channel
                            && entry
                                .capabilities
                                .contains(&stravia_vendor_sdk::Capability::ModelDiscovery)
                    }) {
                        None
                    } else {
                        Some("Provider channel does not support model discovery")
                    }
                }
            }
        };
        reason.map(str::to_owned)
    }

    pub async fn start_provider_model_sync(
        &self,
        started_at: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        let startup = self.storage.providers().list().await?;
        let mut interval = tokio::time::interval_at(
            started_at + FIRST_MODEL_SYNC_DELAY,
            Duration::from_secs(60 * 60),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let gw = self.background_clone();
        self.lifecycle.spawn(async move {
            let mut startup = Some(startup);
            loop {
                tokio::select! {
                    _ = gw.lifecycle.cancellation.cancelled() => return,
                    _ = interval.tick() => {}
                }
                let cutoff = (chrono::Utc::now() - chrono::Duration::days(90)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                if let Err(error) = gw.storage.provider_models().prune_changes(&cutoff).await {
                    tracing::warn!(error = ?error, "model change retention cleanup failed");
                }
                let providers = match startup.take() {
                    Some(providers) => providers,
                    None => match gw.storage.providers().list().await {
                    Ok(providers) => providers,
                    Err(error) => { tracing::warn!(error = ?error, "scheduled provider inventory read failed"); continue; }
                    }
                };
                let mut eligible = Vec::new();
                for provider in providers {
                    if gw.lifecycle.cancellation.is_cancelled() { return; }
                    let state = match gw.storage.provider_models().sync_state(&provider.id).await {
                        Ok(state) => state,
                        Err(error) => { tracing::warn!(provider_id = %provider.id, error = ?error, "scheduled sync preference read failed"); continue; }
                    };
                    if gw.provider_model_pause_reason(&provider, state.automatic_sync).is_some() { continue; }
                    eligible.push(provider.id);
                }
                let batch = sync_batch(eligible, |provider_id| {
                    let connection = &gw;
                    async move {
                        if let Err(error) = connection.sync_provider_inventory(&provider_id, ModelChangeSource::AutomaticSync).await {
                            tracing::warn!(
                                %provider_id,
                                cause = %connection.admin_runtime().sync_failure_cause(&error),
                                error = %error,
                                "automatic model inventory synchronization failed"
                            );
                        }
                    }
                });
                tokio::select! {
                    _ = gw.lifecycle.cancellation.cancelled() => return,
                    () = batch => {}
                }
            }
        });
        Ok(())
    }
}
