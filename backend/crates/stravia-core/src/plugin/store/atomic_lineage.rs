#[cfg(any(test, feature = "test-support"))]
use super::{MemoryAtomicCheckpoint, MemoryPluginStore};
use super::{PluginStorageError, PluginStore, PluginStoreBackend, admission, storage_error};
use crate::storage::pg18::plugins::{Lease, PluginError};

#[cfg(any(test, feature = "test-support"))]
pub(super) async fn validate_memory_atomic_mirror(
    store: &MemoryPluginStore,
    principal: &str,
    admission: &str,
    lease: &str,
) -> Result<(), PluginStorageError> {
    let pool = store
        .history_pool
        .read()
        .expect("history pool lock poisoned")
        .clone();
    if let Some(pool) = pool {
        let live: Option<i64> = sqlx::query_scalar("SELECT 1 FROM vendor_atomic_lineages g JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id WHERE g.principal=$1 AND g.admission_id=$2 AND l.lease_id=$3 AND l.expires_at_ms>$4")
            .bind(principal).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis())
            .fetch_optional(&pool).await.map_err(storage_error)?;
        if live.is_none() {
            return Err(PluginStorageError::StaleOperation);
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
struct MemoryAtomicMirror<'a> {
    principal: &'a str,
    admission: &'a str,
    lease: &'a str,
    expiry: i64,
    created_at: i64,
    history_epoch: i64,
    checkpoint: Option<&'a str>,
    parent: Option<(&'a str, &'a str, &'a str)>,
    fresh: bool,
    create_lineage: bool,
}

#[cfg(any(test, feature = "test-support"))]
async fn mirror_memory_atomic(
    store: &MemoryPluginStore,
    operation: &MemoryAtomicMirror<'_>,
) -> Result<(), PluginStorageError> {
    let MemoryAtomicMirror {
        principal,
        admission,
        lease,
        expiry,
        created_at,
        history_epoch,
        checkpoint,
        parent,
        fresh,
        create_lineage,
    } = *operation;
    let pool = store
        .history_pool
        .read()
        .expect("history pool lock poisoned")
        .clone();
    let Some(pool) = pool else {
        return Ok(());
    };
    let mut tx = pool.begin_write().await.map_err(storage_error)?;
    sqlx::query("UPDATE vendor_atomic_revision SET revision=revision WHERE id=1")
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    if let Some((parent, parent_admission, parent_lease)) = parent {
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM vendor_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2 AND admission_id=$3 AND lease_id=$4").bind(principal).bind(parent).bind(parent_admission).bind(parent_lease).fetch_optional(&mut *tx).await.map_err(storage_error)?;
        if exists.is_none() {
            return Err(PluginStorageError::StaleOperation);
        }
    }
    if !create_lineage {
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2 AND history_epoch=$3")
            .bind(principal).bind(admission).bind(history_epoch).fetch_optional(&mut *tx).await.map_err(storage_error)?;
        if exists.is_none() {
            return Err(PluginStorageError::StaleOperation);
        }
    }
    if !fresh {
        let live: Option<i64> = sqlx::query_scalar("SELECT 1 FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at_ms>$4")
            .bind(principal).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis()).fetch_optional(&mut *tx).await.map_err(storage_error)?;
        if live.is_none() {
            return Err(PluginStorageError::StaleOperation);
        }
    }
    if create_lineage {
        let branched = if let Some((parent, _, _)) = parent {
            let fork_count: Option<i64> = sqlx::query_scalar(
                "UPDATE vendor_atomic_checkpoints SET fork_count=MIN(fork_count+1,2) WHERE principal=$1 AND checkpoint_id=$2 RETURNING fork_count",
            )
            .bind(principal)
            .bind(parent)
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage_error)?;
            fork_count.ok_or(PluginStorageError::StaleOperation)? > 1
        } else {
            false
        };
        let inserted = sqlx::query("INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at_ms,history_epoch,model_turn_cursor,branched) VALUES($1,$2,$3,$4,(SELECT model_turn_cursor FROM vendor_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$5),$6) ON CONFLICT DO NOTHING")
            .bind(principal).bind(admission).bind(created_at).bind(history_epoch).bind(parent.map(|p| p.0)).bind(branched).execute(&mut *tx).await.map_err(storage_error)?.rows_affected();
        if inserted != 1 {
            return Err(PluginStorageError::StaleOperation);
        }
    }
    sqlx::query("INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) VALUES($1,$2,$3,$4) ON CONFLICT(principal,admission_id,lease_id) DO UPDATE SET expires_at_ms=excluded.expires_at_ms")
        .bind(principal).bind(admission).bind(lease).bind(expiry).execute(&mut *tx).await.map_err(storage_error)?;
    if let Some(checkpoint) = checkpoint {
        sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms,model_turn_cursor) VALUES($1,$2,$3,$4,$5,(SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3))")
            .bind(principal).bind(checkpoint).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await.map_err(storage_error)?;
    }
    tx.commit().await.map_err(storage_error)?;
    Ok(())
}

pub(crate) async fn checkpoint_atomic_state_in_tx_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    principal: &str,
    admission: &str,
    checkpoint: &str,
    lease: &str,
) -> Result<(), PluginStorageError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at_ms>$4")
        .bind(principal)
        .bind(admission)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
    if exists.is_none() {
        return Err(PluginStorageError::StaleOperation);
    }
    let inserted = sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms,boundary_head,model_turn_cursor) VALUES($1,$2,$3,$4,$5,(SELECT boundary_head FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3),(SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3)) ON CONFLICT(principal,checkpoint_id) DO NOTHING")
        .bind(principal)
        .bind(checkpoint)
        .bind(admission)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?
        .rows_affected();
    if inserted != 1 {
        return Err(PluginStorageError::Changed);
    }
    sqlx::query("INSERT INTO vendor_atomic_checkpoint_cells(principal,checkpoint_id,vendor_id,provider_id,cell_key,revision,payload,journal_head) SELECT principal,$3,vendor_id,provider_id,cell_key,revision,payload,journal_head FROM vendor_atomic_cells WHERE principal=$1 AND admission_id=$2")
        .bind(principal)
        .bind(admission)
        .bind(checkpoint)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    Ok(())
}

pub(crate) async fn checkpoint_atomic_state_in_tx_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    principal: &str,
    admission: &str,
    checkpoint: &str,
    lease: &str,
) -> Result<(), PluginStorageError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at>to_timestamp($4::bigint/1000.0) FOR UPDATE")
        .bind(principal)
        .bind(admission)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
    if exists.is_none() {
        return Err(PluginStorageError::StaleOperation);
    }
    let inserted = sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at,boundary_head,model_turn_cursor) VALUES($1,$2,$3,$4,to_timestamp($5::bigint/1000.0),(SELECT boundary_head FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3),(SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3)) ON CONFLICT(principal,checkpoint_id) DO NOTHING")
        .bind(principal)
        .bind(checkpoint)
        .bind(admission)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?
        .rows_affected();
    if inserted != 1 {
        return Err(PluginStorageError::Changed);
    }
    sqlx::query("INSERT INTO vendor_atomic_checkpoint_cells(principal,checkpoint_id,vendor_id,provider_id,cell_key,revision,payload,journal_head) SELECT principal,$3,vendor_id,provider_id,cell_key,revision,payload,journal_head FROM vendor_atomic_cells WHERE principal=$1 AND admission_id=$2")
        .bind(principal)
        .bind(admission)
        .bind(checkpoint)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
impl PluginStore {
    pub(crate) fn has_history_pool(&self) -> bool {
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => store
                .history_pool
                .read()
                .expect("history pool lock poisoned")
                .is_some(),
            _ => false,
        }
    }

    pub(crate) async fn history_epoch(&self) -> Result<i64, PluginStorageError> {
        let PluginStoreBackend::Memory(store) = &self.backend else {
            return Err(PluginStorageError::Storage);
        };
        let pool = store
            .history_pool
            .read()
            .expect("history pool lock poisoned")
            .clone();
        match pool {
            Some(pool) => sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
                .fetch_one(&pool)
                .await
                .map_err(storage_error),
            None => Ok(store
                .fallback_epoch
                .load(std::sync::atomic::Ordering::Acquire)),
        }
    }

    pub(crate) async fn attach_atomic_history_pool(
        &self,
        pool: sqlx::SqlitePool,
        admissions: &dyn crate::storage::PromptAdmissionStore,
    ) -> Result<(), PluginStorageError> {
        let PluginStoreBackend::Memory(store) = &self.backend else {
            return Err(PluginStorageError::Storage);
        };
        let history_lock = admissions
            .memory_history_lock()
            .ok_or(PluginStorageError::Storage)?;
        let history_guard = history_lock.write().await;
        if store
            .history_pool
            .read()
            .expect("history pool lock poisoned")
            .is_some()
        {
            return Err(PluginStorageError::Changed);
        }
        admissions
            .clear_memory_locked(&history_guard)
            .await
            .map_err(|_| PluginStorageError::Storage)?;
        let mut data = store.data.write().await;
        let fallback = store
            .fallback_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let mut tx = pool.begin_write().await.map_err(storage_error)?;
        let current: i64 =
            sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
                .fetch_one(&mut *tx)
                .await
                .map_err(storage_error)?;
        let next = current
            .max(fallback)
            .checked_add(1)
            .ok_or(PluginStorageError::Storage)?;
        sqlx::query("UPDATE prompt_admission_epoch SET epoch=$1 WHERE id=1")
            .bind(next)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        sqlx::query("DELETE FROM vendor_atomic_leases")
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        data.atomic_leases.clear();
        tx.commit().await.map_err(storage_error)?;
        *store
            .history_pool
            .write()
            .expect("history pool lock poisoned") = Some(pool);
        Ok(())
    }
}

impl PluginStore {
    #[cfg(test)]
    pub(crate) async fn acquire_atomic_state_lease(
        &self,
        principal: &str,
        admission: &str,
        lease: &str,
    ) -> Result<(), PluginStorageError> {
        self.atomic_state_lease(principal, admission, lease, false, None)
            .await
    }

    pub(crate) async fn acquire_atomic_state_lease_at_epoch(
        &self,
        principal: &str,
        admission: &str,
        lease: &str,
        epoch: i64,
    ) -> Result<(), PluginStorageError> {
        self.atomic_state_lease(principal, admission, lease, false, Some(epoch))
            .await
    }

    pub(crate) async fn renew_atomic_state_lease(
        &self,
        principal: &str,
        admission: &str,
        lease: &str,
    ) -> Result<(), PluginStorageError> {
        self.atomic_state_lease(principal, admission, lease, true, None)
            .await
    }

    async fn atomic_state_lease(
        &self,
        principal: &str,
        admission: &str,
        lease: &str,
        renew: bool,
        expected_epoch: Option<i64>,
    ) -> Result<(), PluginStorageError> {
        macro_rules! lease_sql {
            ($pool:expr, $lock:literal, $pg:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
                if let Some(expected) = expected_epoch {
                    let epoch_sql = if $pg { "SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE" } else { "SELECT epoch FROM prompt_admission_epoch WHERE id=1" };
                    let current: i64 = sqlx::query_scalar(epoch_sql).fetch_one(&mut *tx).await.map_err(storage_error)?;
                    if current != expected { return Err(PluginStorageError::StaleOperation); }
                }
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))").bind(principal).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let now = chrono::Utc::now().timestamp_millis();
                if !renew {
                    let exists: Option<i64> = sqlx::query_scalar("SELECT CAST(1 AS BIGINT) FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2").bind(principal).bind(admission).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                    if exists.is_none() { return Err(PluginStorageError::MissingLineage); }
                    if let Some(expected) = expected_epoch {
                        let lineage_epoch: Option<i64> = sqlx::query_scalar("SELECT history_epoch FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2").bind(principal).bind(admission).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                        if lineage_epoch != Some(expected) { return Err(PluginStorageError::StaleOperation); }
                    }
                }
                let changed = if renew {
                    sqlx::query(if $pg { "UPDATE vendor_atomic_leases SET expires_at=to_timestamp($4::bigint/1000.0) WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at>to_timestamp($5::bigint/1000.0)" } else { "UPDATE vendor_atomic_leases SET expires_at_ms=$4 WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at_ms>$5" })
                        .bind(principal).bind(admission).bind(lease).bind(now + 120_000).bind(now).execute(&mut *tx).await.map_err(storage_error)?.rows_affected()
                } else {
                    sqlx::query(if $pg { "INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at) SELECT principal,admission_id,$3,to_timestamp($4::bigint/1000.0) FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2 ON CONFLICT DO NOTHING" } else { "INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) SELECT principal,admission_id,$3,$4 FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2 ON CONFLICT DO NOTHING" })
                        .bind(principal).bind(admission).bind(lease).bind(now + 120_000).execute(&mut *tx).await.map_err(storage_error)?.rows_affected()
                };
                if changed != 1 { return Err(PluginStorageError::StaleOperation); }
                tx.commit().await.map_err(storage_error)?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let now = chrono::Utc::now().timestamp_millis();
                if !data
                    .atomic_lineages
                    .contains_key(&(principal.to_owned(), admission.to_owned()))
                {
                    return Err(if renew {
                        PluginStorageError::StaleOperation
                    } else {
                        PluginStorageError::MissingLineage
                    });
                }
                if let Some(epoch) = expected_epoch
                    && (self.history_epoch().await? != epoch
                        || data
                            .atomic_lineage_epochs
                            .get(&(principal.to_owned(), admission.to_owned()))
                            != Some(&epoch))
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                let key = (principal.to_owned(), admission.to_owned(), lease.to_owned());
                let expiry = now + 120_000;
                if renew {
                    let previous = *data
                        .atomic_leases
                        .get(&key)
                        .ok_or(PluginStorageError::StaleOperation)?;
                    if previous <= now {
                        return Err(PluginStorageError::StaleOperation);
                    }
                    data.atomic_leases.insert(key.clone(), expiry);
                    let created =
                        data.atomic_lineages[&(principal.to_owned(), admission.to_owned())];
                    if let Err(error) = mirror_memory_atomic(
                        store,
                        &MemoryAtomicMirror {
                            principal,
                            admission,
                            lease,
                            expiry,
                            created_at: created,
                            history_epoch: data.atomic_lineage_epochs
                                [&(principal.to_owned(), admission.to_owned())],
                            checkpoint: None,
                            parent: None,
                            fresh: false,
                            create_lineage: false,
                        },
                    )
                    .await
                    {
                        data.atomic_leases.insert(key, previous);
                        return Err(error);
                    }
                } else {
                    if data.atomic_leases.contains_key(&key) {
                        return Err(PluginStorageError::StaleOperation);
                    }
                    data.atomic_leases.insert(key.clone(), expiry);
                    let created =
                        data.atomic_lineages[&(principal.to_owned(), admission.to_owned())];
                    if let Err(error) = mirror_memory_atomic(
                        store,
                        &MemoryAtomicMirror {
                            principal,
                            admission,
                            lease,
                            expiry,
                            created_at: created,
                            history_epoch: data.atomic_lineage_epochs
                                [&(principal.to_owned(), admission.to_owned())],
                            checkpoint: None,
                            parent: None,
                            fresh: true,
                            create_lineage: false,
                        },
                    )
                    .await
                    {
                        data.atomic_leases.remove(&key);
                        return Err(error);
                    }
                }
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => lease_sql!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                false
            ),
            PluginStoreBackend::Postgres(pool) => lease_sql!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                true
            ),
        }
    }

    #[cfg(test)]
    pub(crate) async fn fork_atomic_state(
        &self,
        principal: &str,
        admission: &str,
        parent_checkpoint: Option<&str>,
        lease: &str,
    ) -> Result<(), PluginStorageError> {
        self.fork_atomic_state_inner(principal, admission, parent_checkpoint, lease, None)
            .await
            .map(|_| ())
    }

    /// SQL-only: fork the prompt's lineage, establish its lease and insert the prompt
    /// atomically. Returns the owned prompt and lease only after commit. A stale
    /// epoch/checkpoint, duplicate lease or failed insertion aborts this fork.
    pub(crate) async fn fork_atomic_state_and_insert_prompt_admission(
        &self,
        parent_checkpoint: Option<String>,
        lease: String,
        expected_epoch: i64,
        prompt: crate::storage::PromptAdmission,
    ) -> anyhow::Result<(crate::storage::PromptAdmission, String, bool)> {
        let job = admission::Admission {
            forked_parent: false,
            prompt,
            parent_checkpoint,
            lease,
            expected_epoch,
        };
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(_) => anyhow::bail!("atomic prompt admission requires SQL"),
            PluginStoreBackend::Sqlite(pool) => self.sqlite_admissions.submit(pool, job).await,
            PluginStoreBackend::Postgres(_) => job.write_postgres(self.pg18_store()?).await,
        }
    }

    pub(crate) async fn fork_atomic_state_at_epoch(
        &self,
        principal: &str,
        admission: &str,
        parent_checkpoint: Option<&str>,
        lease: &str,
        epoch: i64,
    ) -> Result<bool, PluginStorageError> {
        self.fork_atomic_state_inner(principal, admission, parent_checkpoint, lease, Some(epoch))
            .await
    }

    async fn fork_atomic_state_inner(
        &self,
        principal: &str,
        admission: &str,
        parent_checkpoint: Option<&str>,
        lease: &str,
        expected_epoch: Option<i64>,
    ) -> Result<bool, PluginStorageError> {
        // SQLite 在 BEGIN IMMEDIATE 下串行写；PG 连接则与带 prompt 的准入共享父行锁序。
        macro_rules! create_lineage {
            (true, $scope:expr, $tx:expr, $epoch:expr) => {
                $scope.insert_lineage(&mut *$tx, $epoch, parent_checkpoint).await.map_err(fork_error)?
            };
            (false, $scope:expr, $tx:expr, $epoch:expr) => {{
                let (head, cursor, count): (Option<String>, Option<String>, i64) = match parent_checkpoint {
                    Some(parent) => sqlx::query_as(
                        "UPDATE vendor_atomic_checkpoints SET fork_count=MIN(fork_count+1,2) \
                         WHERE principal=$1 AND checkpoint_id=$2 RETURNING boundary_head,model_turn_cursor,fork_count",
                    ).bind(principal).bind(parent).fetch_optional(&mut *$tx).await.map_err(storage_error)?
                        .ok_or(PluginStorageError::MissingLineage)?,
                    None => (None, None, 0),
                };
                sqlx::query("INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at_ms,history_epoch,boundary_head,model_turn_cursor,branched) VALUES($1,$2,$3,$4,$5,$6,$7)")
                    .bind($scope.principal).bind($scope.admission).bind(chrono::Utc::now().timestamp_millis())
                    .bind($epoch).bind(head).bind(cursor).bind(count > 1)
                    .execute(&mut *$tx).await.map_err(storage_error)?;
                None::<&str>
            }};
        }
        fn fork_error(error: PluginError) -> PluginStorageError {
            match error {
                PluginError::MissingLineage => PluginStorageError::MissingLineage,
                _ => PluginStorageError::Storage,
            }
        }
        macro_rules! finish_fork {
            (true, $scope:expr, $tx:expr, $pending:expr) => {
                if let Some(parent) = $pending {
                    $scope
                        .finish_fork(&mut *$tx, parent)
                        .await
                        .map_err(fork_error)?;
                }
            };
            (false, $scope:expr, $tx:expr, $pending:expr) => {
                debug_assert!($pending.is_none());
            };
        }
        macro_rules! fork {
            ($pool:expr, $lock:literal, $pg:tt) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
                let epoch_sql = if $pg { "SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE" } else { "SELECT epoch FROM prompt_admission_epoch WHERE id=1" };
                let current_epoch: i64 = sqlx::query_scalar(epoch_sql).fetch_one(&mut *tx).await.map_err(storage_error)?;
                if expected_epoch.is_some_and(|epoch| epoch != current_epoch) { return Err(PluginStorageError::StaleOperation); }
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))").bind(principal).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let exists: Option<i64> = sqlx::query_scalar("SELECT CAST(1 AS BIGINT) FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2").bind(principal).bind(admission).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                let scope = Lease { principal, admission, id: lease };
                let mut pending = None;
                if exists.is_none() {
                    pending = create_lineage!($pg, scope, tx, current_epoch);
                    if let Some(parent) = parent_checkpoint {
                        sqlx::query("INSERT INTO vendor_atomic_cells(vendor_id,provider_id,principal,admission_id,cell_key,revision,payload,journal_head) SELECT vendor_id,provider_id,principal,$3,cell_key,revision,payload,journal_head FROM vendor_atomic_checkpoint_cells WHERE principal=$1 AND checkpoint_id=$2")
                            .bind(principal).bind(parent).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                    }
                } else if expected_epoch.is_some() {
                    let lineage_epoch: i64 = sqlx::query_scalar("SELECT history_epoch FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2").bind(principal).bind(admission).fetch_one(&mut *tx).await.map_err(storage_error)?;
                    if lineage_epoch != current_epoch { return Err(PluginStorageError::StaleOperation); }
                }
                let inserted = sqlx::query(if $pg { "INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at) VALUES($1,$2,$3,to_timestamp($4::bigint/1000.0)) ON CONFLICT DO NOTHING" } else { "INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING" })
                    .bind(principal).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis() + 120_000).execute(&mut *tx).await.map_err(storage_error)?.rows_affected();
                if inserted != 1 { return Err(PluginStorageError::StaleOperation); }
                finish_fork!($pg, scope, tx, pending);
                tx.commit().await.map_err(storage_error)?;
                Ok(exists.is_none() && parent_checkpoint.is_some())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let current_epoch = self.history_epoch().await?;
                if expected_epoch.is_some_and(|epoch| epoch != current_epoch) {
                    return Err(PluginStorageError::StaleOperation);
                }
                let lineage = (principal.to_owned(), admission.to_owned());
                if expected_epoch.is_some()
                    && data.atomic_lineages.contains_key(&lineage)
                    && data.atomic_lineage_epochs.get(&lineage) != Some(&current_epoch)
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                let parent_identity = parent_checkpoint
                    .map(|parent| {
                        data.atomic_checkpoints
                            .get(&(principal.to_owned(), parent.to_owned()))
                            .map(|checkpoint| {
                                (
                                    parent.to_owned(),
                                    checkpoint.admission_id.clone(),
                                    checkpoint.lease_id.clone(),
                                )
                            })
                            .ok_or(PluginStorageError::MissingLineage)
                    })
                    .transpose()?;
                let new_lineage = !data.atomic_lineages.contains_key(&lineage);
                let mut incremented_parent = None;
                if new_lineage {
                    let mut branched = false;
                    if let Some(parent) = parent_checkpoint {
                        let parent_key = (principal.to_owned(), parent.to_owned());
                        let (cells, boundary_head, model_turn_cursor, fork_count) = {
                            let checkpoint = data
                                .atomic_checkpoints
                                .get_mut(&parent_key)
                                .ok_or(PluginStorageError::StaleOperation)?;
                            incremented_parent = Some((parent_key, checkpoint.fork_count));
                            checkpoint.fork_count = (checkpoint.fork_count + 1).min(2);
                            (
                                checkpoint.cells.clone(),
                                checkpoint.boundary_head.clone(),
                                checkpoint.model_turn_cursor.clone(),
                                checkpoint.fork_count,
                            )
                        };
                        branched = fork_count > 1;
                        if let Some(cursor) = model_turn_cursor {
                            data.atomic_lineage_cursors.insert(lineage.clone(), cursor);
                        }
                        if let Some(head) = boundary_head {
                            data.atomic_lineage_boundary_heads
                                .insert(lineage.clone(), head);
                        }
                        for ((vendor, provider, key), snapshot) in cells {
                            data.atomic_lineage_cells
                                .entry(lineage.clone())
                                .or_default()
                                .insert((vendor.clone(), provider.clone(), key.clone()));
                            data.atomic_cells.insert(
                                (
                                    vendor,
                                    provider,
                                    principal.to_owned(),
                                    admission.to_owned(),
                                    key,
                                ),
                                snapshot,
                            );
                        }
                    }
                    data.atomic_lineages
                        .insert(lineage.clone(), chrono::Utc::now().timestamp_millis());
                    data.atomic_lineage_epochs
                        .insert(lineage.clone(), current_epoch);
                    data.atomic_lineage_branched
                        .insert(lineage.clone(), branched);
                }
                let lease_key = (principal.to_owned(), admission.to_owned(), lease.to_owned());
                if data.atomic_leases.contains_key(&lease_key) {
                    return Err(PluginStorageError::StaleOperation);
                }
                let expiry = chrono::Utc::now().timestamp_millis() + 120_000;
                data.atomic_leases.insert(lease_key.clone(), expiry);
                let created = data.atomic_lineages[&(principal.to_owned(), admission.to_owned())];
                if let Err(error) = mirror_memory_atomic(
                    store,
                    &MemoryAtomicMirror {
                        principal,
                        admission,
                        lease,
                        expiry,
                        created_at: created,
                        history_epoch: current_epoch,
                        checkpoint: None,
                        parent: parent_identity.as_ref().map(|(id, admission, lease)| {
                            (id.as_str(), admission.as_str(), lease.as_str())
                        }),
                        fresh: true,
                        create_lineage: new_lineage,
                    },
                )
                .await
                {
                    data.atomic_leases.remove(&lease_key);
                    if new_lineage {
                        if let Some((parent_key, previous)) = incremented_parent
                            && let Some(checkpoint) = data.atomic_checkpoints.get_mut(&parent_key)
                        {
                            checkpoint.fork_count = previous;
                        }
                        data.atomic_lineages.remove(&lineage);
                        data.atomic_lineage_epochs.remove(&lineage);
                        data.atomic_lineage_boundary_heads.remove(&lineage);
                        data.atomic_lineage_cursors.remove(&lineage);
                        data.atomic_lineage_branched.remove(&lineage);
                        data.atomic_lineage_cells.remove(&lineage);
                        data.atomic_cells
                            .retain(|(_, _, p, a, _), _| p != principal || a != admission);
                    }
                    return Err(error);
                }
                Ok(incremented_parent.is_some())
            }
            PluginStoreBackend::Sqlite(pool) => fork!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                false
            ),
            PluginStoreBackend::Postgres(pool) => fork!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                true
            ),
        }
    }

    /// 仅创建该分支的原始租约可归还计数。失败前缀恢复仍需 lineage 和 prompt。
    pub(crate) async fn release_uncommitted_fork(
        &self,
        principal: &str,
        admission: &str,
        parent_checkpoint: &str,
        lease: &str,
    ) -> Result<bool, PluginStorageError> {
        macro_rules! release {
            ($pool:expr, $pg:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock_shared(7342179085017261)")
                        .execute(&mut *tx).await.map_err(storage_error)?;
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))")
                        .bind(principal).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                    // 等待正在写入的 checkpoint 提交，再用新语句快照检查。
                    sqlx::query("SELECT lease_id FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 ORDER BY lease_id FOR UPDATE")
                        .bind(principal).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let deleted = sqlx::query("DELETE FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND NOT EXISTS (SELECT 1 FROM vendor_atomic_checkpoints WHERE principal=$1 AND admission_id=$2)")
                    .bind(principal).bind(admission).bind(lease).execute(&mut *tx).await.map_err(storage_error)?;
                if deleted.rows_affected() != 1 { return Ok(false); }
                if sqlx::query(Lease::RETURN_LINEAR_FORK).bind(principal).bind(parent_checkpoint)
                    .execute(&mut *tx).await.map_err(storage_error)?.rows_affected() == 0
                    && sqlx::query(Lease::SATURATED_FORK).bind(principal).bind(parent_checkpoint)
                        .fetch_optional(&mut *tx).await.map_err(storage_error)?.is_none() {
                    return Ok(false);
                }
                tx.commit().await.map_err(storage_error)?;
                Ok::<_, PluginStorageError>(true)
            }};
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => release!(pool, false),
            PluginStoreBackend::Postgres(pool) => release!(pool, true),
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let key = (principal.to_owned(), admission.to_owned(), lease.to_owned());
                if !data.atomic_leases.contains_key(&key)
                    || data
                        .atomic_checkpoints
                        .iter()
                        .any(|((owner, _), checkpoint)| {
                            owner == principal && checkpoint.admission_id == admission
                        })
                {
                    return Ok(false);
                }
                let Some(parent) = data
                    .atomic_checkpoints
                    .get_mut(&(principal.to_owned(), parent_checkpoint.to_owned()))
                else {
                    return Ok(false);
                };
                // 持有内存写锁，镜像提交后才发布；镜像失败无需撤销内存修改。
                let pool = store
                    .history_pool
                    .read()
                    .expect("history pool lock poisoned")
                    .clone();
                if let Some(pool) = pool
                    && !release!(pool, false)?
                {
                    return Ok(false);
                }
                if parent.fork_count == 1 {
                    parent.fork_count = 0;
                }
                data.atomic_leases.remove(&key);
                Ok(true)
            }
        }
    }

    pub(crate) async fn checkpoint_atomic_state(
        &self,
        principal: &str,
        admission: &str,
        checkpoint: &str,
        lease: &str,
    ) -> Result<(), PluginStorageError> {
        macro_rules! checkpoint {
            ($pool:expr, $lock:literal, $pg:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))").bind(principal).bind(admission).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let exists: Option<i64> = sqlx::query_scalar(if $pg { "SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at>to_timestamp($4::bigint/1000.0)" } else { "SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at_ms>$4" }).bind(principal).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis()).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                if exists.is_none() { return Err(PluginStorageError::StaleOperation); }
                let inserted = sqlx::query(if $pg { "INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at,boundary_head,model_turn_cursor) VALUES($1,$2,$3,$4,to_timestamp($5::bigint/1000.0),(SELECT boundary_head FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3),(SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3)) ON CONFLICT(principal,checkpoint_id) DO NOTHING" } else { "INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms,boundary_head,model_turn_cursor) VALUES($1,$2,$3,$4,$5,(SELECT boundary_head FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3),(SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$3)) ON CONFLICT(principal,checkpoint_id) DO NOTHING" })
                    .bind(principal).bind(checkpoint).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await.map_err(storage_error)?.rows_affected();
                if inserted != 1 { return Err(PluginStorageError::Changed); }
                sqlx::query("INSERT INTO vendor_atomic_checkpoint_cells(principal,checkpoint_id,vendor_id,provider_id,cell_key,revision,payload,journal_head) SELECT principal,$3,vendor_id,provider_id,cell_key,revision,payload,journal_head FROM vendor_atomic_cells WHERE principal=$1 AND admission_id=$2")
                    .bind(principal).bind(admission).bind(checkpoint).execute(&mut *tx).await.map_err(storage_error)?;
                tx.commit().await.map_err(storage_error)?;
                Ok(())
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                if !data
                    .atomic_leases
                    .get(&(principal.to_owned(), admission.to_owned(), lease.to_owned()))
                    .is_some_and(|expiry| *expiry > chrono::Utc::now().timestamp_millis())
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                let id = (principal.to_owned(), checkpoint.to_owned());
                if data.atomic_checkpoints.contains_key(&id) {
                    return Err(PluginStorageError::Changed);
                }
                let cells = data
                    .atomic_lineage_cells
                    .get(&(principal.to_owned(), admission.to_owned()))
                    .into_iter()
                    .flatten()
                    .map(|(vendor, provider, key)| {
                        let snapshot = data
                            .atomic_cells
                            .get(&(
                                vendor.clone(),
                                provider.clone(),
                                principal.to_owned(),
                                admission.to_owned(),
                                key.clone(),
                            ))
                            .expect("lineage cell index is consistent");
                        (
                            (vendor.clone(), provider.clone(), key.clone()),
                            snapshot.clone(),
                        )
                    })
                    .collect();
                let boundary_head = data
                    .atomic_lineage_boundary_heads
                    .get(&(principal.to_owned(), admission.to_owned()))
                    .cloned();
                let model_turn_cursor = data
                    .atomic_lineage_cursors
                    .get(&(principal.to_owned(), admission.to_owned()))
                    .cloned();
                data.atomic_checkpoints.insert(
                    id.clone(),
                    MemoryAtomicCheckpoint {
                        admission_id: admission.to_owned(),
                        lease_id: lease.to_owned(),
                        created_at_ms: chrono::Utc::now().timestamp_millis(),
                        boundary_head,
                        model_turn_cursor,
                        fork_count: 0,
                        cells,
                    },
                );
                let expiry = data.atomic_leases
                    [&(principal.to_owned(), admission.to_owned(), lease.to_owned())];
                let created = data.atomic_lineages[&(principal.to_owned(), admission.to_owned())];
                if let Err(error) = mirror_memory_atomic(
                    store,
                    &MemoryAtomicMirror {
                        principal,
                        admission,
                        lease,
                        expiry,
                        created_at: created,
                        history_epoch: data.atomic_lineage_epochs
                            [&(principal.to_owned(), admission.to_owned())],
                        checkpoint: Some(checkpoint),
                        parent: None,
                        fresh: false,
                        create_lineage: false,
                    },
                )
                .await
                {
                    data.atomic_checkpoints.remove(&id);
                    return Err(error);
                }
                Ok(())
            }
            PluginStoreBackend::Sqlite(pool) => checkpoint!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                false
            ),
            PluginStoreBackend::Postgres(pool) => checkpoint!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                true
            ),
        }
    }
}
