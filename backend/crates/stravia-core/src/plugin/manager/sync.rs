use super::super::store::InstallIdentity;
use super::*;
use futures::FutureExt;

const RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub(super) struct RecoveryFailure {
    identity: InstallIdentity,
    source_id: Option<String>,
    failed_at: Instant,
}

impl VendorPlugins {
    fn has_loaded_install(&self, identity: &InstallIdentity) -> bool {
        self.entries
            .read()
            .get(&identity.vendor_id)
            .is_some_and(|entry| {
                entry.loaded.is_some()
                    && InstallIdentity::new(&entry.record, entry_is_fallback(entry)) == *identity
            })
    }

    /// Reconciles all committed installations for management reads and background
    /// maintenance. Recovery failures leave the exact committed record unavailable
    /// and are retried after 30 seconds or an explicit source refresh. Storage or
    /// concurrent identity changes are returned without publishing stale code.
    /// Existing execution leases are never replaced, cancelled or replayed.
    pub async fn synchronize(&self, gw: &Gateway) -> anyhow::Result<()> {
        self.synchronize_inner(Some(gw), None, false).boxed().await
    }

    /// Synchronizes only the package resolving this provider/profile before a new
    /// admission. Other vendors' recovery I/O cannot delay this call. Must run
    /// before taking an execution/publication lease and without `updates` held.
    pub async fn synchronize_vendor(&self, gw: &Gateway, vendor_id: &str) -> anyhow::Result<()> {
        self.synchronize_inner(Some(gw), Some(vendor_id), false)
            .boxed()
            .await
    }

    /// Makes failed revisions from this source eligible for immediate recovery
    /// after an explicit refresh. In-flight recovery and other sources are intact.
    pub(crate) fn clear_recovery_failures(&self, source_id: &str) {
        self.recovery_failures
            .write()
            .retain(|_, failure| failure.source_id.as_deref() != Some(source_id));
    }

    /// Refreshes the fallback package before catalog exports. Market packages
    /// cannot own the fallback role, so this path needs no market recovery.
    pub(crate) async fn synchronize_catalog(&self) -> anyhow::Result<()> {
        self.synchronize_inner(None, None, true).boxed().await
    }

    async fn synchronize_inner(
        &self,
        gw: Option<&Gateway>,
        vendor_id: Option<&str>,
        catalog_only: bool,
    ) -> anyhow::Result<()> {
        // Serialize only the database snapshot and local bookkeeping with local
        // commits. Never hold updates while waiting for preparation resources,
        // artifact downloads or component compilation.
        let records = {
            let _update = self.updates.lock().await;
            if let Some(vendor_id) = vendor_id {
                let mut candidates = self.store.resolve_installs(vendor_id).await?;
                if !candidates.iter().any(|item| item.vendor_id == vendor_id) {
                    // 缺失时还要撤销其他实例已卸载的 fallback，不能让 resolved_entry 再选到它。
                    let mut entries = self.entries.write();
                    let mut failures = self.recovery_failures.write();
                    entries.remove(vendor_id);
                    failures.remove(vendor_id);
                    entries.retain(|id, entry| {
                        if entry_is_fallback(entry)
                            && !candidates.iter().any(|item| item.vendor_id == *id)
                        {
                            failures.remove(id);
                            return false;
                        }
                        true
                    });
                }
                candidates.retain(|item| !self.has_loaded_install(item));
                candidates
            } else {
                let records = self.store.list().await?;
                let installed: BTreeSet<_> = records
                    .iter()
                    .map(|record| record.vendor_id.as_str())
                    .collect();
                self.entries
                    .write()
                    .retain(|id, _| installed.contains(id.as_str()));
                self.recovery_failures
                    .write()
                    .retain(|id, _| installed.contains(id.as_str()));
                records.iter().map(InstallIdentity::from).collect()
            }
        };
        let mut first_error = None;
        for record in records {
            if catalog_only
                && !record.is_fallback
                && !self
                    .entries
                    .read()
                    .get(&record.vendor_id)
                    .is_some_and(entry_is_fallback)
            {
                continue;
            }
            if let Err(error) = self.synchronize_record(gw, record.vendor_id).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn synchronize_record(
        &self,
        gw: Option<&Gateway>,
        vendor_id: String,
    ) -> anyhow::Result<()> {
        // Locks are per package and weakly retained, so an unrelated vendor never
        // waits for this package's network or compiler. Cancellation drops the
        // guard; a later call can resume recovery without a stuck preparing flag.
        let recovery = {
            let mut locks = self.recovery_locks.lock();
            locks.retain(|_, lock| lock.strong_count() != 0);
            match locks.get(&vendor_id).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(vendor_id.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        let _recovery = recovery.lock().await;
        let mut record;
        let identity;
        {
            let _update = self.updates.lock().await;
            let current = self.store.get(&vendor_id).await?;
            let Some(current) = current else {
                self.entries.write().remove(&vendor_id);
                self.recovery_failures.write().remove(&vendor_id);
                return Err(super::super::store::PluginStorageError::Changed.into());
            };
            // A queued caller adopts the snapshot current when its package lock
            // becomes available, rather than redownloading an obsolete revision.
            record = current;
            identity = InstallIdentity::from(&record);
            if self.has_loaded_install(&identity) {
                return Ok(());
            }
            // An observed committed revision must never execute as an older local
            // implementation, even while recovery is pending or cooling down.
            let mut unavailable = record.clone();
            unavailable.component = Bytes::new();
            self.entries.write().insert(
                record.vendor_id.clone(),
                Entry {
                    record: unavailable,
                    loaded: None,
                    retired_profiles: BTreeSet::new(),
                },
            );
            if self
                .recovery_failures
                .read()
                .get(&record.vendor_id)
                .is_some_and(|failure| {
                    failure.identity == identity
                        && failure.failed_at.elapsed() < RECOVERY_RETRY_INTERVAL
                })
            {
                return Ok(());
            }
        }

        let loaded = self.load_synchronized(gw, &record).await;
        let _update = self.updates.lock().await;
        let current = self.store.get(&record.vendor_id).await?;
        if !current
            .as_ref()
            .is_some_and(|current| InstallIdentity::from(current) == identity)
        {
            match current {
                Some(mut current) => {
                    let mut entries = self.entries.write();
                    if !entries.get(&current.vendor_id).is_some_and(|entry| {
                        InstallIdentity::from(&entry.record) == InstallIdentity::from(&current)
                    }) {
                        current.component = Bytes::new();
                        entries.insert(
                            current.vendor_id.clone(),
                            Entry {
                                record: current,
                                loaded: None,
                                retired_profiles: BTreeSet::new(),
                            },
                        );
                    }
                }
                None => {
                    self.entries.write().remove(&record.vendor_id);
                    self.recovery_failures.write().remove(&record.vendor_id);
                }
            }
            return Err(super::super::store::PluginStorageError::Changed.into());
        }
        match loaded {
            Ok(loaded) => {
                record.descriptor = serde_json::to_string(loaded.component.descriptor())?;
                record.component = Bytes::new();
                self.recovery_failures.write().remove(&record.vendor_id);
                self.entries.write().insert(
                    record.vendor_id.clone(),
                    Entry {
                        record,
                        loaded: Some(loaded),
                        retired_profiles: BTreeSet::new(),
                    },
                );
            }
            Err(_) => {
                let source_id = record
                    .origin
                    .as_deref()
                    .and_then(|origin| serde_json::from_str::<PluginInstallOrigin>(origin).ok())
                    .map(|origin| origin.source_id);
                self.recovery_failures.write().insert(
                    record.vendor_id.clone(),
                    RecoveryFailure {
                        identity,
                        source_id,
                        failed_at: Instant::now(),
                    },
                );
                tracing::warn!(vendor_id = %record.vendor_id, revision = record.revision,
                    "committed vendor plugin is unavailable on this instance");
            }
        }
        Ok(())
    }

    async fn load_synchronized(
        &self,
        gw: Option<&Gateway>,
        record: &InstalledPlugin,
    ) -> anyhow::Result<AdmittedPlugin> {
        if record.source == PluginSource::Builtin.as_str()
            && let Some(bundle) = self.bundled.plugins.get(&record.vendor_id)
            && bundle.digest == record.digest
        {
            return AdmittedPlugin::new(bundle.loaded.clone(), &self.shapes);
        }
        let bytes = match &self.artifacts {
            Some(artifacts) => match artifacts.read(&record.digest).await {
                Ok(bytes) => bytes,
                Err(_) if record.source == PluginSource::Marketplace.as_str() => {
                    tracing::debug!(vendor_id = %record.vendor_id, "recovering exact installed market artifact");
                    let gw = gw.ok_or_else(|| {
                        anyhow::anyhow!("fallback market packages are not supported")
                    })?;
                    let bytes = gw
                        .marketplace
                        .recover_component(gw, record)
                        .await
                        .map_err(|_| anyhow::anyhow!("installed plugin recovery failed"))?;
                    artifacts.store(&record.digest, bytes.clone()).await?;
                    bytes
                }
                Err(error) => return Err(error),
            },
            None => record.component.clone(),
        };
        anyhow::ensure!(
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                &Sha256::digest(&bytes).into()
            ) == record.digest,
            "installed plugin component digest does not match its record"
        );
        let mut loaded = self.runtime.load(&bytes).await?;
        anyhow::ensure!(
            loaded.descriptor().vendor_id == record.vendor_id
                && loaded.descriptor().version.to_string() == record.version,
            "installed plugin identity does not match its record"
        );
        if let Some(artifacts) = &self.artifacts {
            loaded = loaded.with_source(artifacts.source(&record.digest));
        }
        let admitted = AdmittedPlugin::new(loaded, &self.shapes)?;
        record_admission(&self.runtime, &admitted.component).await;
        Ok(admitted)
    }
}
