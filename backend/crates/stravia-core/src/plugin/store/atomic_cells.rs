use stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES;

use super::{
    AtomicStateKey, AtomicStateSnapshot, PluginStorageError, PluginStore, PluginStoreBackend,
    storage_error,
};
#[cfg(any(test, feature = "test-support"))]
use super::{resolve_installed_plugin, validate_memory_atomic_mirror};

type AtomicLoadRow = (i64, Option<i64>, Option<Vec<u8>>, Option<String>);

macro_rules! atomic_load_sql { ($expiry:literal) => { concat!("WITH args AS (SELECT CAST($1 AS TEXT) AS provider_id, CAST($2 AS TEXT) AS vendor_id, CAST($3 AS TEXT) AS principal, CAST($4 AS TEXT) AS admission_id, CAST($5 AS TEXT) AS lease_id, CAST($6 AS TEXT) AS cell_key, CAST($7 AS BIGINT) AS now_ms, CAST($8 AS BIGINT) AS fence) SELECT v.data_epoch, c.revision, c.payload, c.journal_head FROM args a JOIN providers p ON p.id=a.provider_id AND p.vendor=a.vendor_id JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) LEFT JOIN vendor_atomic_cells c ON c.provider_id=a.provider_id AND c.vendor_id=a.vendor_id AND c.principal=a.principal AND c.admission_id=a.admission_id AND c.cell_key=a.cell_key WHERE (a.fence IS NULL OR EXISTS (SELECT 1 FROM vendor_atomic_provider_fences f WHERE f.provider_id=a.provider_id AND f.generation=a.fence)) AND (a.principal='' OR EXISTS (SELECT 1 FROM vendor_atomic_leases l WHERE l.principal=a.principal AND l.admission_id=a.admission_id AND l.lease_id=a.lease_id AND ", $expiry, "))") }; }

fn atomic_load_result(
    row: Option<AtomicLoadRow>,
    data_epoch: i64,
) -> Result<(AtomicStateSnapshot, bool), PluginStorageError> {
    let (epoch, revision, payload, journal_head) = row.ok_or(PluginStorageError::StaleOperation)?;
    if epoch != data_epoch {
        return Err(PluginStorageError::StaleOperation);
    }
    Ok((
        AtomicStateSnapshot {
            revision: revision.unwrap_or(0) as u64,
            payload,
            journal_head,
        },
        false,
    ))
}

type BoundaryRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);

macro_rules! boundary_candidates_sql { ($expiry:literal) => { concat!("WITH RECURSIVE args AS (SELECT CAST($1 AS TEXT) AS vendor_id, CAST($2 AS TEXT) AS provider_id, CAST($3 AS TEXT) AS principal, CAST($4 AS TEXT) AS admission_id, CAST($5 AS TEXT) AS lease_id, CAST($6 AS BIGINT) AS now_ms), valid AS (SELECT g.boundary_head FROM args a JOIN providers p ON p.id=a.provider_id AND p.vendor=a.vendor_id JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) JOIN vendor_atomic_lineages g ON g.principal=a.principal AND g.admission_id=a.admission_id JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id AND l.lease_id=a.lease_id AND ", $expiry, "), chain AS (SELECT f.*, 0 AS depth FROM vendor_atomic_boundary_facts f JOIN valid v ON f.node_id=v.boundary_head JOIN args a ON f.principal=a.principal UNION ALL SELECT f.*, c.depth+1 FROM vendor_atomic_boundary_facts f JOIN chain c ON f.node_id=c.previous_id JOIN args a ON f.principal=a.principal) SELECT c.boundary_id,c.window_id,c.source_admission_id,c.source_item_gap,c.source_unit_gap,c.prefix_hash,c.controls_hash FROM valid v CROSS JOIN args a LEFT JOIN chain c ON c.vendor_id=a.vendor_id AND c.provider_id=a.provider_id AND c.provider_fence=(SELECT generation FROM vendor_atomic_provider_fences WHERE provider_id=a.provider_id) ORDER BY c.depth DESC") }; }

fn decode_boundary_rows(
    rows: Vec<BoundaryRow>,
) -> Result<Vec<crate::generation_chain::HistoryBoundaryCandidate>, PluginStorageError> {
    if rows.is_empty() {
        return Err(PluginStorageError::StaleOperation);
    }
    rows.into_iter()
        .filter_map(|(id, window, admission, item, unit, prefix, controls)| {
            id.as_ref()?;
            Some((|| {
                Ok(crate::generation_chain::HistoryBoundaryCandidate {
                    id: id.ok_or(PluginStorageError::Storage)?,
                    window_id: uuid::Uuid::parse_str(
                        window.as_deref().ok_or(PluginStorageError::Storage)?,
                    )
                    .map_err(|_| PluginStorageError::Storage)?,
                    source_admission_id: admission.ok_or(PluginStorageError::Storage)?,
                    source_item_gap: u64::try_from(item.ok_or(PluginStorageError::Storage)?)
                        .map_err(|_| PluginStorageError::Storage)?,
                    source_unit_gap: u64::try_from(unit.ok_or(PluginStorageError::Storage)?)
                        .map_err(|_| PluginStorageError::Storage)?,
                    source_prefix_hash: prefix
                        .ok_or(PluginStorageError::Storage)?
                        .try_into()
                        .map_err(|_| PluginStorageError::Storage)?,
                    source_controls_hash: controls
                        .ok_or(PluginStorageError::Storage)?
                        .try_into()
                        .map_err(|_| PluginStorageError::Storage)?,
                })
            })())
        })
        .collect()
}

impl PluginStore {
    pub(crate) async fn open_atomic_provider_fence(
        &self,
        vendor: &str,
        provider: &str,
        epoch: i64,
    ) -> Result<i64, PluginStorageError> {
        const EXISTING: &str = "SELECT v.data_epoch, f.generation FROM providers p JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) LEFT JOIN vendor_atomic_provider_fences f ON f.provider_id=p.id WHERE p.id=$1 AND p.vendor=$2";
        macro_rules! open {
            ($pool:expr, $gate:literal, $revision:literal, $pg:expr) => {{
                // The snapshot validates owner, epoch and fence together. A later reset
                // revokes this generation when the caller actually uses it.
                let existing: Option<(i64, Option<i64>)> = sqlx::query_as(EXISTING)
                    .bind(provider).bind(vendor).fetch_optional($pool).await.map_err(storage_error)?;
                match existing {
                    Some((current, Some(fence))) if current == epoch => return Ok(fence),
                    Some((current, None)) if current == epoch => {},
                    _ => return Err(PluginStorageError::StaleOperation),
                }
                // Serialize creation with reset/delete and recheck after taking locks.
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($gate).execute(&mut *tx).await.map_err(storage_error)?;
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('provider:' || $1),hashtext($2))").bind(vendor).bind(provider).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let valid: Option<i64> = sqlx::query_scalar("SELECT v.data_epoch FROM providers p JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) WHERE p.id=$1 AND p.vendor=$2")
                    .bind(provider).bind(vendor).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                if valid != Some(epoch) { return Err(PluginStorageError::StaleOperation); }
                let existing: Option<i64> = sqlx::query_scalar("SELECT generation FROM vendor_atomic_provider_fences WHERE provider_id=$1").bind(provider).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                let fence = if let Some(fence) = existing { fence } else {
                    let fence: i64 = sqlx::query_scalar($revision).fetch_one(&mut *tx).await.map_err(storage_error)?;
                    sqlx::query("INSERT INTO vendor_atomic_provider_fences(provider_id,generation) VALUES($1,$2)").bind(provider).bind(fence).execute(&mut *tx).await.map_err(storage_error)?;
                    fence
                };
                tx.commit().await.map_err(storage_error)?;
                Ok(fence)
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                let owner = providers
                    .iter()
                    .any(|p| p.id == provider && p.vendor.as_deref() == Some(vendor));
                if !owner {
                    return Err(PluginStorageError::StaleOperation);
                }
                {
                    let data = store.data.read().await;
                    let valid = resolve_installed_plugin(&data.installed, vendor)
                        .is_some_and(|v| v.data_epoch == epoch);
                    if !valid {
                        return Err(PluginStorageError::StaleOperation);
                    }
                    if let Some(fence) = data.atomic_provider_fences.get(provider) {
                        return Ok(*fence);
                    }
                }
                let mut data = store.data.write().await;
                let valid = resolve_installed_plugin(&data.installed, vendor)
                    .is_some_and(|v| v.data_epoch == epoch);
                if !valid {
                    return Err(PluginStorageError::StaleOperation);
                }
                if let Some(fence) = data.atomic_provider_fences.get(provider) {
                    return Ok(*fence);
                }
                data.atomic_revision = data
                    .atomic_revision
                    .checked_add(1)
                    .ok_or(PluginStorageError::Storage)?;
                let fence = data.atomic_revision;
                data.atomic_provider_fences
                    .insert(provider.to_owned(), fence);
                Ok(fence)
            }
            PluginStoreBackend::Sqlite(pool) => open!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                "UPDATE vendor_atomic_revision SET revision=revision+1 WHERE id=1 RETURNING revision",
                false
            ),
            PluginStoreBackend::Postgres(pool) => open!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                "SELECT 1::bigint",
                true
            ),
        }
    }

    pub(crate) async fn validate_atomic_provider_fence(
        &self,
        vendor: &str,
        provider: &str,
        epoch: i64,
        fence: i64,
    ) -> Result<(), PluginStorageError> {
        const SQL: &str = "SELECT v.data_epoch FROM providers p JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) JOIN vendor_atomic_provider_fences f ON f.provider_id=p.id WHERE p.id=$1 AND p.vendor=$2 AND f.generation=$3";
        let valid = match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                let data = store.data.read().await;
                providers
                    .iter()
                    .any(|p| p.id == provider && p.vendor.as_deref() == Some(vendor))
                    && resolve_installed_plugin(&data.installed, vendor)
                        .is_some_and(|v| v.data_epoch == epoch)
                    && data.atomic_provider_fences.get(provider) == Some(&fence)
            }
            PluginStoreBackend::Sqlite(pool) => {
                sqlx::query_scalar::<_, i64>(SQL)
                    .bind(provider)
                    .bind(vendor)
                    .bind(fence)
                    .fetch_optional(pool)
                    .await
                    .map_err(storage_error)?
                    == Some(epoch)
            }
            PluginStoreBackend::Postgres(pool) => {
                sqlx::query_scalar::<_, i64>(SQL)
                    .bind(provider)
                    .bind(vendor)
                    .bind(fence)
                    .fetch_optional(pool)
                    .await
                    .map_err(storage_error)?
                    == Some(epoch)
            }
        };
        if valid {
            Ok(())
        } else {
            Err(PluginStorageError::StaleOperation)
        }
    }

    pub(crate) async fn history_boundary_candidates(
        &self,
        vendor: &str,
        provider: &str,
        principal: &str,
        admission: &str,
        lease: &str,
    ) -> Result<Vec<crate::generation_chain::HistoryBoundaryCandidate>, PluginStorageError> {
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                let data = store.data.read().await;
                if !providers
                    .iter()
                    .any(|p| p.id == provider && p.vendor.as_deref() == Some(vendor))
                    || resolve_installed_plugin(&data.installed, vendor).is_none()
                    || !data
                        .atomic_leases
                        .get(&(principal.to_owned(), admission.to_owned(), lease.to_owned()))
                        .is_some_and(|expiry| *expiry > chrono::Utc::now().timestamp_millis())
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                validate_memory_atomic_mirror(store, principal, admission, lease).await?;
                let mut cursor = data
                    .atomic_lineage_boundary_heads
                    .get(&(principal.to_owned(), admission.to_owned()))
                    .map(String::as_str);
                let mut candidates = Vec::new();
                while let Some(id) = cursor {
                    let fact = data
                        .boundary_facts
                        .get(id)
                        .ok_or(PluginStorageError::Storage)?;
                    if fact.principal != principal {
                        return Err(PluginStorageError::Storage);
                    }
                    if fact.vendor_id == vendor
                        && fact.provider_id == provider
                        && data.atomic_provider_fences.get(provider) == Some(&fact.provider_fence)
                    {
                        candidates.push(fact.candidate.clone());
                    }
                    cursor = fact.previous.as_deref();
                }
                candidates.reverse();
                Ok(candidates)
            }
            PluginStoreBackend::Sqlite(pool) => {
                let rows: Vec<BoundaryRow> =
                    sqlx::query_as(boundary_candidates_sql!("l.expires_at_ms>a.now_ms"))
                        .bind(vendor)
                        .bind(provider)
                        .bind(principal)
                        .bind(admission)
                        .bind(lease)
                        .bind(chrono::Utc::now().timestamp_millis())
                        .fetch_all(pool)
                        .await
                        .map_err(storage_error)?;
                decode_boundary_rows(rows)
            }
            PluginStoreBackend::Postgres(pool) => {
                let rows: Vec<BoundaryRow> = sqlx::query_as(boundary_candidates_sql!(
                    "l.expires_at>to_timestamp(a.now_ms/1000.0)"
                ))
                .bind(vendor)
                .bind(provider)
                .bind(principal)
                .bind(admission)
                .bind(lease)
                .bind(chrono::Utc::now().timestamp_millis())
                .fetch_all(pool)
                .await
                .map_err(storage_error)?;
                decode_boundary_rows(rows)
            }
        }
    }

    pub(crate) async fn has_atomic_state(
        &self,
        vendor_id: &str,
        provider_id: &str,
    ) -> Result<bool, PluginStorageError> {
        const SQL: &str = "SELECT EXISTS(SELECT CAST(1 AS BIGINT) FROM vendor_atomic_cells WHERE vendor_id=$1 AND provider_id=$2 UNION ALL SELECT CAST(1 AS BIGINT) FROM vendor_atomic_checkpoint_cells WHERE vendor_id=$1 AND provider_id=$2)";
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let data = store.data.read().await;
                Ok(data
                    .atomic_cells
                    .keys()
                    .any(|(v, p, _, _, _)| v == vendor_id && p == provider_id)
                    || data.atomic_checkpoints.values().any(|checkpoint| {
                        checkpoint
                            .cells
                            .iter()
                            .any(|((v, p, _), _)| v == vendor_id && p == provider_id)
                    }))
            }
            PluginStoreBackend::Sqlite(pool) => sqlx::query_scalar(SQL)
                .bind(vendor_id)
                .bind(provider_id)
                .fetch_one(pool)
                .await
                .map_err(storage_error),
            PluginStoreBackend::Postgres(pool) => sqlx::query_scalar(SQL)
                .bind(vendor_id)
                .bind(provider_id)
                .fetch_one(pool)
                .await
                .map_err(storage_error),
        }
    }

    #[cfg(test)]
    pub(crate) async fn load_atomic_state(
        &self,
        key: &AtomicStateKey<'_>,
    ) -> Result<AtomicStateSnapshot, PluginStorageError> {
        self.atomic_state(key, None, None)
            .await
            .map(|(snapshot, _)| snapshot)
    }

    #[cfg(test)]
    pub(crate) async fn compare_exchange_atomic_state(
        &self,
        key: &AtomicStateKey<'_>,
        expected_revision: u64,
        payload: Option<&[u8]>,
    ) -> Result<bool, PluginStorageError> {
        self.atomic_state(key, Some((expected_revision, payload)), None)
            .await
            .map(|(_, changed)| changed)
    }

    pub(crate) async fn load_atomic_state_fenced(
        &self,
        key: &AtomicStateKey<'_>,
        provider_fence: i64,
    ) -> Result<AtomicStateSnapshot, PluginStorageError> {
        self.atomic_state(key, None, Some(provider_fence))
            .await
            .map(|(snapshot, _)| snapshot)
    }

    pub(crate) async fn compare_exchange_atomic_state_fenced(
        &self,
        key: &AtomicStateKey<'_>,
        expected_revision: u64,
        payload: Option<&[u8]>,
        provider_fence: i64,
    ) -> Result<bool, PluginStorageError> {
        self.atomic_state(
            key,
            Some((expected_revision, payload)),
            Some(provider_fence),
        )
        .await
        .map(|(_, changed)| changed)
    }

    async fn atomic_state(
        &self,
        identity: &AtomicStateKey<'_>,
        update: Option<(u64, Option<&[u8]>)>,
        provider_fence: Option<i64>,
    ) -> Result<(AtomicStateSnapshot, bool), PluginStorageError> {
        let AtomicStateKey {
            vendor_id,
            provider_id,
            data_epoch,
            principal,
            admission,
            lease,
            key,
        } = *identity;
        if key.len() > 128
            || update
                .is_some_and(|(_, payload)| payload.is_some_and(|p| p.len() > MAX_PAYLOAD_BYTES))
        {
            return Err(PluginStorageError::Limit);
        }
        let (principal, admission, lease) = match (principal, admission, lease) {
            (None, None, None) => ("", "", ""),
            (Some(p), Some(a), Some(l)) if !p.is_empty() && !a.is_empty() && !l.is_empty() => {
                (p, a, l)
            }
            _ => return Err(PluginStorageError::StaleOperation),
        };
        if update.is_none() {
            match &self.backend {
                #[cfg(any(test, feature = "test-support"))]
                PluginStoreBackend::Memory(store) => {
                    let providers = store.providers.read().await;
                    let data = store.data.read().await;
                    let owner = providers
                        .iter()
                        .find(|p| p.id == provider_id)
                        .and_then(|p| p.vendor.as_deref())
                        == Some(vendor_id);
                    let epoch = resolve_installed_plugin(&data.installed, vendor_id)
                        .is_some_and(|v| v.data_epoch == data_epoch);
                    if !owner
                        || !epoch
                        || (!principal.is_empty()
                            && !data
                                .atomic_leases
                                .get(&(
                                    principal.to_owned(),
                                    admission.to_owned(),
                                    lease.to_owned(),
                                ))
                                .is_some_and(|expiry| {
                                    *expiry > chrono::Utc::now().timestamp_millis()
                                }))
                    {
                        return Err(PluginStorageError::StaleOperation);
                    }
                    if provider_fence.is_some_and(|fence| {
                        data.atomic_provider_fences.get(provider_id) != Some(&fence)
                    }) {
                        return Err(PluginStorageError::StaleOperation);
                    }
                    if !principal.is_empty() {
                        validate_memory_atomic_mirror(store, principal, admission, lease).await?;
                    }
                    let cell = (
                        vendor_id.to_owned(),
                        provider_id.to_owned(),
                        principal.to_owned(),
                        admission.to_owned(),
                        key.to_owned(),
                    );
                    return Ok((
                        data.atomic_cells.get(&cell).cloned().unwrap_or_default(),
                        false,
                    ));
                }
                PluginStoreBackend::Sqlite(pool) => {
                    let row: Option<AtomicLoadRow> =
                        sqlx::query_as(atomic_load_sql!("l.expires_at_ms>a.now_ms"))
                            .bind(provider_id)
                            .bind(vendor_id)
                            .bind(principal)
                            .bind(admission)
                            .bind(lease)
                            .bind(key)
                            .bind(chrono::Utc::now().timestamp_millis())
                            .bind(provider_fence)
                            .fetch_optional(pool)
                            .await
                            .map_err(storage_error)?;
                    return atomic_load_result(row, data_epoch);
                }
                PluginStoreBackend::Postgres(pool) => {
                    let row: Option<AtomicLoadRow> = sqlx::query_as(atomic_load_sql!(
                        "l.expires_at>to_timestamp(a.now_ms/1000.0)"
                    ))
                    .bind(provider_id)
                    .bind(vendor_id)
                    .bind(principal)
                    .bind(admission)
                    .bind(lease)
                    .bind(key)
                    .bind(chrono::Utc::now().timestamp_millis())
                    .bind(provider_fence)
                    .fetch_optional(pool)
                    .await
                    .map_err(storage_error)?;
                    return atomic_load_result(row, data_epoch);
                }
            }
        }
        macro_rules! sql {
            ($pool:expr, $lock:literal, $owner:literal, $pg:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
                if $pg {
                    let (namespace, first, second) = if principal.is_empty() { ("provider:", vendor_id, provider_id) } else { ("lineage:", principal, admission) };
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1 || $2),hashtext($3))").bind(namespace).bind(first).bind(second).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let valid: Option<i64> = sqlx::query_scalar($owner)
                    .bind(provider_id).bind(vendor_id).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                if valid != Some(data_epoch) { return Err(PluginStorageError::StaleOperation); }
                if let Some(fence) = provider_fence {
                    let current: Option<i64> = sqlx::query_scalar("SELECT generation FROM vendor_atomic_provider_fences WHERE provider_id=$1").bind(provider_id).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                    if current != Some(fence) { return Err(PluginStorageError::StaleOperation); }
                }
                if !principal.is_empty() {
                    let exists: Option<i64> = sqlx::query_scalar(if $pg { "SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at>to_timestamp($4::bigint/1000.0)" } else { "SELECT CAST(1 AS BIGINT) FROM vendor_atomic_leases WHERE principal=$1 AND admission_id=$2 AND lease_id=$3 AND expires_at_ms>$4" })
                        .bind(principal).bind(admission).bind(lease).bind(chrono::Utc::now().timestamp_millis()).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                    if exists.is_none() { return Err(PluginStorageError::StaleOperation); }
                }
                let row: Option<(i64, Option<Vec<u8>>, Option<String>)> = sqlx::query_as("SELECT revision,payload,journal_head FROM vendor_atomic_cells WHERE vendor_id=$1 AND provider_id=$2 AND principal=$3 AND admission_id=$4 AND cell_key=$5")
                    .bind(vendor_id).bind(provider_id).bind(principal).bind(admission).bind(key).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                let snapshot = row.map(|(revision,payload,journal_head)| AtomicStateSnapshot { revision: revision as u64, payload, journal_head }).unwrap_or_default();
                let mut changed = false;
                if let Some((expected, payload)) = update {
                    if snapshot.revision == expected {
                        if snapshot.revision == 0 {
                            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vendor_atomic_cells WHERE vendor_id=$1 AND provider_id=$2 AND principal=$3 AND admission_id=$4")
                                .bind(vendor_id).bind(provider_id).bind(principal).bind(admission).fetch_one(&mut *tx).await.map_err(storage_error)?;
                            if count >= 16 { return Err(PluginStorageError::Limit); }
                        }
                        let revision: i64 = if $pg {
                            i64::try_from(snapshot.revision).ok().and_then(|r| r.checked_add(1)).ok_or(PluginStorageError::Storage)?
                        } else {
                            sqlx::query_scalar("UPDATE vendor_atomic_revision SET revision=revision+1 WHERE id=1 RETURNING revision").fetch_one(&mut *tx).await.map_err(storage_error)?
                        };
                        sqlx::query("INSERT INTO vendor_atomic_cells(vendor_id,provider_id,principal,admission_id,cell_key,revision,payload) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(vendor_id,provider_id,principal,admission_id,cell_key) DO UPDATE SET revision=excluded.revision,payload=excluded.payload,journal_head=NULL")
                            .bind(vendor_id).bind(provider_id).bind(principal).bind(admission).bind(key).bind(revision).bind(payload).execute(&mut *tx).await.map_err(storage_error)?;
                        changed = true;
                    }
                }
                tx.commit().await.map_err(storage_error)?;
                Ok((snapshot, changed))
            }};
        }
        match &self.backend {
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let providers = store.providers.read().await;
                let mut data = store.data.write().await;
                let owner = providers
                    .iter()
                    .find(|p| p.id == provider_id)
                    .and_then(|p| p.vendor.as_deref())
                    == Some(vendor_id);
                let epoch = resolve_installed_plugin(&data.installed, vendor_id)
                    .is_some_and(|v| v.data_epoch == data_epoch);
                if !owner
                    || !epoch
                    || (!principal.is_empty()
                        && !data
                            .atomic_leases
                            .get(&(principal.to_owned(), admission.to_owned(), lease.to_owned()))
                            .is_some_and(|expiry| *expiry > chrono::Utc::now().timestamp_millis()))
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                if provider_fence.is_some_and(|fence| {
                    data.atomic_provider_fences.get(provider_id) != Some(&fence)
                }) {
                    return Err(PluginStorageError::StaleOperation);
                }
                if !principal.is_empty() {
                    validate_memory_atomic_mirror(store, principal, admission, lease).await?;
                }
                let cell = (
                    vendor_id.to_owned(),
                    provider_id.to_owned(),
                    principal.to_owned(),
                    admission.to_owned(),
                    key.to_owned(),
                );
                let snapshot = data.atomic_cells.get(&cell).cloned().unwrap_or_default();
                let mut changed = false;
                if let Some((expected, payload)) = update
                    && snapshot.revision == expected
                {
                    if snapshot.revision == 0
                        && data
                            .atomic_cells
                            .keys()
                            .filter(|(v, p, pr, a, _)| {
                                v == vendor_id
                                    && p == provider_id
                                    && pr == principal
                                    && a == admission
                            })
                            .count()
                            >= 16
                    {
                        return Err(PluginStorageError::Limit);
                    }
                    data.atomic_revision = data
                        .atomic_revision
                        .checked_add(1)
                        .ok_or(PluginStorageError::Storage)?;
                    let revision = data.atomic_revision as u64;
                    if !principal.is_empty() {
                        data.atomic_lineage_cells
                            .entry((principal.to_owned(), admission.to_owned()))
                            .or_default()
                            .insert((vendor_id.to_owned(), provider_id.to_owned(), key.to_owned()));
                    }
                    data.atomic_cells.insert(
                        cell,
                        AtomicStateSnapshot {
                            revision,
                            payload: payload.map(<[u8]>::to_vec),
                            journal_head: None,
                        },
                    );
                    changed = true;
                }
                Ok((snapshot, changed))
            }
            PluginStoreBackend::Sqlite(pool) => sql!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                "SELECT v.data_epoch FROM providers p JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) WHERE p.id=$1 AND p.vendor=$2",
                false
            ),
            PluginStoreBackend::Postgres(pool) => sql!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                "SELECT v.data_epoch FROM providers p JOIN vendor_plugins v ON v.vendor_id=COALESCE((SELECT vendor_id FROM vendor_plugins WHERE vendor_id=p.vendor),(SELECT fb.vendor_id FROM vendor_plugins fb WHERE fb.descriptor->>'kind'='fallback' LIMIT 1)) WHERE p.id=$1 AND p.vendor=$2 FOR SHARE OF p,v",
                true
            ),
        }
    }
}
