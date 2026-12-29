use super::*;
use stravia_runtime_contract::Principal;

/// 单次调用独占的临时主体。不能从外部指定主体，也不发布历史或 checkpoint。
pub(crate) struct TemporaryConversation {
    principal: Principal,
    store: Option<PluginStore>,
}

impl TemporaryConversation {
    pub(crate) fn principal(&self) -> &Principal {
        &self.principal
    }

    pub(crate) async fn close(mut self) -> anyhow::Result<()> {
        let task = self.start_cleanup();
        task.await?
    }

    fn start_cleanup(&mut self) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let store = self
            .store
            .take()
            .expect("temporary conversation closed once");
        let owner = self.principal.continuation_key();
        tokio::spawn(async move {
            let result = store.clear_temporary_conversation(&owner).await;
            if let Err(error) = &result {
                tracing::warn!(%error, "failed to release temporary vendor conversation");
            }
            result
        })
    }
}

impl Drop for TemporaryConversation {
    fn drop(&mut self) {
        // 调用方被取消时，清理任务仍须独立完成。
        if self.store.is_some() {
            if tokio::runtime::Handle::try_current().is_ok() {
                drop(self.start_cleanup());
            } else {
                tracing::warn!(
                    "temporary vendor conversation left for lease expiry outside runtime"
                );
            }
        }
    }
}

impl PluginStore {
    pub(crate) fn temporary_conversation(&self) -> TemporaryConversation {
        TemporaryConversation {
            principal: Principal::new(format!("temporary:{}", uuid::Uuid::new_v4())),
            store: Some(self.clone()),
        }
    }

    async fn clear_temporary_conversation(&self, owner: &str) -> anyhow::Result<()> {
        // 使用和 GC 相同的写屏障，避免取消中的插件操作在清理后重新发布状态。
        macro_rules! clear {
            ($pool:expr, $lock:literal, $content:ident) => {{
                let mut tx = $pool.begin_write().await?;
                sqlx::query($lock).execute(&mut *tx).await?;
                for query in [
                    "DELETE FROM vendor_atomic_leases WHERE principal=$1",
                    "DELETE FROM vendor_atomic_cells WHERE principal=$1",
                    "DELETE FROM vendor_atomic_lineages WHERE principal=$1",
                ] {
                    sqlx::query(query).bind(owner).execute(&mut *tx).await?;
                }
                // 临时根没有继承节点；按租约 pin 定位新节点，级联释放 pin，避免扫描全部历史。
                let bodies: Vec<i64> = sqlx::query_scalar(
                    "DELETE FROM vendor_atomic_journal_nodes WHERE principal=$1 AND node_id IN
                     (SELECT node_id FROM vendor_atomic_journal_pins WHERE principal=$1)
                     RETURNING content_id",
                )
                .bind(owner)
                .fetch_all(&mut *tx)
                .await?;
                crate::content_store::$content::enqueue_unreferenced(&mut *tx, &bodies).await?;
                tx.commit().await?;
            }};
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => clear!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                sqlite
            ),
            PluginStoreBackend::Postgres(pool) => clear!(
                pool,
                "SELECT pg_advisory_xact_lock(7342179085017261)",
                postgres
            ),
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let pool = store
                    .history_pool
                    .read()
                    .map_err(|_| anyhow::anyhow!("atomic history pool lock poisoned"))?
                    .clone();
                if let Some(pool) = pool {
                    clear!(
                        pool,
                        "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                        sqlite
                    );
                }
                data.atomic_leases.retain(|(p, ..), _| p != owner);
                data.atomic_cells.retain(|(_, _, p, ..), _| p != owner);
                data.atomic_lineage_cells.retain(|(p, _), _| p != owner);
                data.atomic_lineages.retain(|(p, _), _| p != owner);
                data.atomic_lineage_epochs.retain(|(p, _), _| p != owner);
                data.atomic_lineage_cursors.retain(|(p, _), _| p != owner);
                data.atomic_lineage_branched.retain(|(p, _), _| p != owner);
                data.atomic_lineage_boundary_heads
                    .retain(|(p, _), _| p != owner);
                data.journal_pins.retain(|(p, ..), _| p != owner);
                data.journal_nodes.retain(|_, node| node.principal != owner);
            }
        }
        Ok(())
    }

    /// Reclaim only unreferenced conversation-scoped state. SQLite serializes
    /// writers; PostgreSQL uses the exclusive atomic-state GC gate.
    pub(crate) async fn sweep_conversation_atomic_state(
        &self,
        cutoff_ms: i64,
        admissions: &dyn crate::storage::PromptAdmissionStore,
    ) -> anyhow::Result<u64> {
        self.collect_conversation_atomic_state(cutoff_ms, admissions)
            .await
    }

    pub(crate) async fn clear_conversation_atomic_state(
        &self,
        admissions: &dyn crate::storage::PromptAdmissionStore,
    ) -> anyhow::Result<u64> {
        macro_rules! clear_sql {
            ($pool:expr, $lock:literal) => {{
                let mut tx = $pool.begin_write().await?;
                sqlx::query($lock).execute(&mut *tx).await?;
                let changed =
                    sqlx::query("UPDATE prompt_admission_epoch SET epoch=epoch+1 WHERE id=1")
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                anyhow::ensure!(changed == 1, "prompt admission epoch unavailable");
                sqlx::query("DELETE FROM prompt_admissions")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM vendor_atomic_leases")
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }};
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => clear_sql!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1"
            ),
            PluginStoreBackend::Postgres(pool) => {
                clear_sql!(pool, "SELECT pg_advisory_xact_lock(7342179085017261)")
            }
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let lock = admissions
                    .memory_history_lock()
                    .ok_or_else(|| anyhow::anyhow!("memory admission history lock unavailable"))?;
                let guard = lock.write().await;
                admissions.clear_memory_locked(&guard).await?;
                let mut data = store.data.write().await;
                data.atomic_leases.clear();
                let pool = store
                    .history_pool
                    .read()
                    .map_err(|_| anyhow::anyhow!("atomic history pool lock poisoned"))?
                    .clone();
                if let Some(pool) = pool {
                    let mut tx = pool.begin_write().await?;
                    let changed =
                        sqlx::query("UPDATE prompt_admission_epoch SET epoch=epoch+1 WHERE id=1")
                            .execute(&mut *tx)
                            .await?
                            .rows_affected();
                    anyhow::ensure!(changed == 1, "prompt admission epoch unavailable");
                    sqlx::query("DELETE FROM vendor_atomic_leases")
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                }
            }
        }
        self.collect_conversation_atomic_state(i64::MAX, admissions)
            .await
    }

    async fn collect_conversation_atomic_state(
        &self,
        cutoff_ms: i64,
        _admissions: &dyn crate::storage::PromptAdmissionStore,
    ) -> anyhow::Result<u64> {
        let now = chrono::Utc::now().timestamp_millis();
        macro_rules! checkpoint_predicate {
            () => { "created_at_ms < $1 AND NOT EXISTS (SELECT 1 FROM prompt_admissions a WHERE a.principal=vendor_atomic_checkpoints.principal AND a.id=vendor_atomic_checkpoints.admission_id) AND NOT EXISTS (SELECT 1 FROM vendor_atomic_leases l WHERE l.principal=vendor_atomic_checkpoints.principal AND l.admission_id=vendor_atomic_checkpoints.admission_id AND l.expires_at_ms > $2) AND NOT EXISTS (SELECT 1 FROM turn_node_atomic_checkpoints r WHERE r.principal=vendor_atomic_checkpoints.principal AND r.checkpoint_id=vendor_atomic_checkpoints.checkpoint_id) AND NOT EXISTS (SELECT 1 FROM native_compaction_atomic_checkpoints r WHERE r.principal=vendor_atomic_checkpoints.principal AND r.checkpoint_id=vendor_atomic_checkpoints.checkpoint_id)" };
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                sqlx::query("UPDATE vendor_atomic_revision SET revision=revision WHERE id=1")
                    .execute(&mut *tx)
                    .await?;
                let mut deleted = sqlx::query(concat!(
                    "DELETE FROM vendor_atomic_checkpoints WHERE ",
                    checkpoint_predicate!()
                ))
                .bind(cutoff_ms)
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                sqlx::query("DELETE FROM vendor_atomic_leases WHERE expires_at_ms <= $1")
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                deleted = deleted.saturating_add(sqlx::query("DELETE FROM vendor_atomic_cells WHERE principal <> '' AND EXISTS (SELECT 1 FROM vendor_atomic_lineages g WHERE g.principal=vendor_atomic_cells.principal AND g.admission_id=vendor_atomic_cells.admission_id AND g.created_at_ms < $2) AND NOT EXISTS (SELECT 1 FROM prompt_admissions a WHERE a.principal=vendor_atomic_cells.principal AND a.id=vendor_atomic_cells.admission_id) AND NOT EXISTS (SELECT 1 FROM vendor_atomic_leases l WHERE l.principal=vendor_atomic_cells.principal AND l.admission_id=vendor_atomic_cells.admission_id AND l.expires_at_ms > $1)")
                    .bind(now).bind(cutoff_ms).execute(&mut *tx).await?.rows_affected());
                deleted = deleted.saturating_add(sqlx::query("DELETE FROM vendor_atomic_lineages WHERE created_at_ms < $2 AND NOT EXISTS (SELECT 1 FROM prompt_admissions a WHERE a.principal=vendor_atomic_lineages.principal AND a.id=vendor_atomic_lineages.admission_id) AND NOT EXISTS (SELECT 1 FROM vendor_atomic_leases l WHERE l.principal=vendor_atomic_lineages.principal AND l.admission_id=vendor_atomic_lineages.admission_id AND l.expires_at_ms > $1)")
                    .bind(now).bind(cutoff_ms).execute(&mut *tx).await?.rows_affected());
                tx.commit().await?;
                Ok(deleted)
            }
            PluginStoreBackend::Postgres(_) => {
                let age = chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_sub(cutoff_ms)
                    .clamp(0, 3_155_760_000_000);
                let stats = self
                    .pg18_store()?
                    .collect_plugin_state(256, std::time::Duration::from_millis(age as u64))
                    .await?;
                Ok(stats.deleted)
            }
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                // Serialize memory publication with collection. SQL turn and compaction
                // attachments take the revision lock, but never the memory lock.
                let mut data = store.data.write().await;
                let pool = store
                    .history_pool
                    .read()
                    .map_err(|_| anyhow::anyhow!("atomic history pool lock poisoned"))?
                    .clone();
                let mut live: BTreeSet<_> = data
                    .atomic_leases
                    .iter()
                    .filter(|(_, expires)| **expires > now)
                    .map(|((principal, admission, _), _)| (principal.clone(), admission.clone()))
                    .collect();
                for (principal, admission_id) in data.atomic_lineages.keys() {
                    if !live.contains(&(principal.clone(), admission_id.clone()))
                        && _admissions.get(principal, admission_id).await?.is_some()
                    {
                        live.insert((principal.clone(), admission_id.clone()));
                    }
                }
                let mut dead: BTreeSet<_> = data
                    .atomic_lineages
                    .iter()
                    .filter(|(key, created)| **created < cutoff_ms && !live.contains(*key))
                    .map(|(key, _)| key.clone())
                    .collect();
                let candidates: Vec<_> = data
                    .atomic_checkpoints
                    .iter()
                    .filter(|((principal, _), checkpoint)| {
                        checkpoint.created_at_ms < cutoff_ms
                            && !live.contains(&(principal.clone(), checkpoint.admission_id.clone()))
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                let mut removed = Vec::new();
                if let Some(pool) = pool {
                    let mut tx = pool.begin_write().await?;
                    sqlx::query("UPDATE vendor_atomic_revision SET revision=revision WHERE id=1")
                        .execute(&mut *tx)
                        .await?;
                    // A cancelled or failed mirror may have committed an SQL lease
                    // after memory fencing failed. It remains publication authority
                    // until its actual expiry and must protect the snapshot too.
                    let sql_live: BTreeSet<(String, String)> = sqlx::query_as("SELECT DISTINCT principal, admission_id FROM vendor_atomic_leases WHERE expires_at_ms > $1")
                        .bind(now).fetch_all(&mut *tx).await?.into_iter().collect();
                    dead.retain(|key| !sql_live.contains(key));
                    for (principal, checkpoint) in candidates {
                        if data
                            .atomic_checkpoints
                            .get(&(principal.clone(), checkpoint.clone()))
                            .is_some_and(|snapshot| {
                                sql_live
                                    .contains(&(principal.clone(), snapshot.admission_id.clone()))
                            })
                        {
                            continue;
                        }
                        let referenced: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM turn_node_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2 UNION ALL SELECT 1 FROM native_compaction_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2)")
                            .bind(&principal).bind(&checkpoint).fetch_one(&mut *tx).await?;
                        if referenced == 0 {
                            sqlx::query("DELETE FROM vendor_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2")
                                .bind(&principal).bind(&checkpoint).execute(&mut *tx).await?;
                            removed.push((principal, checkpoint));
                        }
                    }
                    for (principal, admission) in &dead {
                        sqlx::query("DELETE FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2")
                            .bind(principal).bind(admission).execute(&mut *tx).await?;
                    }
                    sqlx::query("DELETE FROM vendor_atomic_leases WHERE expires_at_ms <= $1")
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                } else {
                    removed = candidates;
                }
                let mut deleted = 0u64;
                for key in removed {
                    deleted += u64::from(data.atomic_checkpoints.remove(&key).is_some());
                }
                data.atomic_leases.retain(|_, expires| *expires > now);
                for (principal, admission) in dead {
                    if let Some(cells) = data
                        .atomic_lineage_cells
                        .remove(&(principal.clone(), admission.clone()))
                    {
                        for (vendor, provider, key) in cells {
                            deleted += u64::from(
                                data.atomic_cells
                                    .remove(&(
                                        vendor,
                                        provider,
                                        principal.clone(),
                                        admission.clone(),
                                        key,
                                    ))
                                    .is_some(),
                            );
                        }
                    }
                    let lineage = (principal, admission);
                    data.atomic_lineage_boundary_heads.remove(&lineage);
                    data.atomic_lineage_cursors.remove(&lineage);
                    data.atomic_lineage_branched.remove(&lineage);
                    data.atomic_lineage_epochs.remove(&lineage);
                    deleted += u64::from(data.atomic_lineages.remove(&lineage).is_some());
                }
                Ok(deleted)
            }
        }
    }
}
