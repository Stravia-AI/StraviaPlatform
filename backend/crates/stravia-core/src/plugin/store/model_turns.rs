use serde::{Deserialize, Serialize};

use crate::plugin::atomic_lease::PendingModelTurn;
use crate::plugin::execution::AtomicConversationContext;

#[cfg(any(test, feature = "test-support"))]
use super::validate_memory_atomic_mirror;
use super::{PluginStorageError, PluginStore, PluginStoreBackend, storage_error};

/// 已发布推理结果的来源。不含模型、路由、刷新令牌或插件版本。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EffectiveProvider {
    pub(in crate::plugin) vendor_id: String,
    pub(in crate::plugin) provider_id: String,
    pub(in crate::plugin) oauth_connection_id: Option<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelTurnCursor {
    version: u8,
    model_turn_id: String,
    pub(crate) index: u64,
    first_provider_id: String,
    pub(crate) mixed_providers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::plugin) effective_provider: Option<EffectiveProvider>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) trajectory_epoch: u64,
    #[serde(skip)]
    pub(crate) lineage_branched: bool,
}

impl ModelTurnCursor {
    /// 单调推进生效连接与轨迹世代（单一事实源，供落盘批提交与内存只读投影共用）。
    ///
    /// - 首次建立生效连接（`None -> Some(next)`）：记录连接，`trajectory_epoch` 保持 `0`；
    /// - 连续同生效连接：不推进；
    /// - 生效连接变化（含跨供应商与同供应商跨账号/跨 OAuth 切换及 A -> B -> A 切回）：
    ///   `trajectory_epoch` 单调递增并更新 `effective_provider`。
    pub(crate) fn advance_effective_provider(
        current: &mut Option<EffectiveProvider>,
        trajectory_epoch: &mut u64,
        next: &EffectiveProvider,
    ) -> bool {
        if current.as_ref() == Some(next) {
            return false;
        }
        if current.is_some() {
            *trajectory_epoch = trajectory_epoch.saturating_add(1);
        }
        *current = Some(next.clone());
        true
    }

    /// 结合持久化游标与尚未刷盘的 `PendingModelTurn` 队列，只读投影当前生效连接与轨迹世代。
    pub(crate) fn project_effective_state(
        persisted: Option<&Self>,
        pending: &[PendingModelTurn],
    ) -> (Option<EffectiveProvider>, u64) {
        let mut effective = persisted.and_then(|cursor| cursor.effective_provider.clone());
        let mut epoch = persisted.map_or(0, |cursor| cursor.trajectory_epoch);
        for turn in pending {
            if let PendingModelTurn::Completed(provider) = turn {
                Self::advance_effective_provider(&mut effective, &mut epoch, provider);
            }
        }
        (effective, epoch)
    }

    /// 非空队列按发布顺序整体演算；中途失败时不得写回前缀。
    fn apply_batch(
        mut cursor: Option<Self>,
        turns: &[PendingModelTurn],
    ) -> Result<(Self, bool), PluginStorageError> {
        let mut changed = false;
        for turn in turns {
            let (next, modified) = Self::apply_pending(cursor, turn)?;
            cursor = Some(next);
            changed |= modified;
        }
        Ok((cursor.ok_or(PluginStorageError::MissingLineage)?, changed))
    }

    fn encode_batch(
        encoded: Option<&str>,
        turns: &[PendingModelTurn],
    ) -> Result<Option<String>, PluginStorageError> {
        let previous = encoded
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| PluginStorageError::Storage)?;
        let (cursor, changed) = Self::apply_batch(previous, turns)?;
        changed
            .then(|| serde_json::to_string(&cursor))
            .transpose()
            .map_err(|_| PluginStorageError::Storage)
    }

    fn apply_pending(
        previous: Option<Self>,
        turn: &PendingModelTurn,
    ) -> Result<(Self, bool), PluginStorageError> {
        match turn {
            PendingModelTurn::Register {
                model_turn_id,
                provider_id,
            } => Self::register(previous, model_turn_id, provider_id, None),
            PendingModelTurn::Completed(provider) => {
                // 完成顺序不必等于注册顺序；不得重登记或倒退正在执行的轮次。
                let mut cursor = previous.ok_or(PluginStorageError::MissingLineage)?;
                if cursor.version != 1 {
                    return Err(PluginStorageError::Storage);
                }
                let changed = Self::advance_effective_provider(
                    &mut cursor.effective_provider,
                    &mut cursor.trajectory_epoch,
                    provider,
                );
                Ok((cursor, changed))
            }
        }
    }

    fn register(
        previous: Option<Self>,
        model_turn_id: &str,
        provider_id: &str,
        registered_index: Option<u64>,
    ) -> Result<(Self, bool), PluginStorageError> {
        let Some(mut cursor) = previous else {
            if registered_index.is_some() {
                return Err(PluginStorageError::StaleOperation);
            }
            return Ok((
                Self {
                    version: 1,
                    model_turn_id: model_turn_id.to_owned(),
                    index: 0,
                    first_provider_id: provider_id.to_owned(),
                    mixed_providers: false,
                    effective_provider: None,
                    trajectory_epoch: 0,
                    lineage_branched: false,
                },
                true,
            ));
        };
        if cursor.version != 1 {
            return Err(PluginStorageError::Storage);
        }
        let mut changed = false;
        if let Some(index) = registered_index {
            if index > cursor.index
                || (index == cursor.index) != (cursor.model_turn_id == model_turn_id)
            {
                return Err(PluginStorageError::StaleOperation);
            }
        } else if cursor.model_turn_id != model_turn_id {
            cursor.index = cursor
                .index
                .checked_add(1)
                .ok_or(PluginStorageError::Limit)?;
            cursor.model_turn_id = model_turn_id.to_owned();
            changed = true;
        }
        if !cursor.mixed_providers && cursor.first_provider_id != provider_id {
            cursor.mixed_providers = true;
            changed = true;
        }
        Ok((cursor, changed))
    }
}

pub(crate) async fn apply_pending_model_turns_in_tx_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    principal: &str,
    admission: &str,
    lease: &str,
    turns: &[PendingModelTurn],
) -> Result<(), PluginStorageError> {
    if turns.is_empty() {
        return Ok(());
    }
    let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
        .fetch_one(&mut *tx)
        .await
        .map_err(storage_error)?;
    let row: Option<(Option<String>,)> = sqlx::query_as("SELECT g.model_turn_cursor FROM vendor_atomic_lineages g JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id WHERE g.principal=$1 AND g.admission_id=$2 AND g.history_epoch=$3 AND l.lease_id=$4 AND l.expires_at_ms>$5")
        .bind(principal)
        .bind(admission)
        .bind(epoch)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
    let encoded = row.ok_or(PluginStorageError::StaleOperation)?.0;
    if let Some(encoded) = ModelTurnCursor::encode_batch(encoded.as_deref(), turns)? {
        sqlx::query(
            "UPDATE vendor_atomic_lineages SET model_turn_cursor=$3 WHERE principal=$1 AND admission_id=$2",
        )
        .bind(principal)
        .bind(admission)
        .bind(encoded)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    }
    Ok(())
}

pub(crate) async fn apply_pending_model_turns_in_tx_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    principal: &str,
    admission: &str,
    lease: &str,
    turns: &[PendingModelTurn],
) -> Result<(), PluginStorageError> {
    if turns.is_empty() {
        return Ok(());
    }
    let epoch: i64 =
        sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await
            .map_err(storage_error)?;
    let row: Option<(Option<String>,)> = sqlx::query_as("SELECT g.model_turn_cursor FROM vendor_atomic_lineages g JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id WHERE g.principal=$1 AND g.admission_id=$2 AND g.history_epoch=$3 AND l.lease_id=$4 AND l.expires_at>to_timestamp($5::bigint/1000.0)")
        .bind(principal)
        .bind(admission)
        .bind(epoch)
        .bind(lease)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
    let encoded = row.ok_or(PluginStorageError::StaleOperation)?.0;
    if let Some(encoded) = ModelTurnCursor::encode_batch(encoded.as_deref(), turns)? {
        sqlx::query(
            "UPDATE vendor_atomic_lineages SET model_turn_cursor=$3 WHERE principal=$1 AND admission_id=$2",
        )
        .bind(principal)
        .bind(admission)
        .bind(encoded)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    }
    Ok(())
}

impl PluginStore {
    pub(crate) async fn register_model_turn(
        &self,
        context: &AtomicConversationContext,
        model_turn_id: &str,
        provider_id: &str,
        registered_index: Option<u64>,
    ) -> Result<ModelTurnCursor, PluginStorageError> {
        let mut cursor = self
            .update_model_turn_cursor(context, |previous| {
                ModelTurnCursor::register(previous, model_turn_id, provider_id, registered_index)
            })
            .await?;
        if let Some(index) = registered_index {
            cursor.index = index;
            if cursor.model_turn_id != model_turn_id {
                cursor.model_turn_id = model_turn_id.to_owned();
            }
        }
        Ok(cursor)
    }

    async fn update_model_turn_cursor(
        &self,
        context: &AtomicConversationContext,
        update: impl Fn(Option<ModelTurnCursor>) -> Result<(ModelTurnCursor, bool), PluginStorageError>,
    ) -> Result<ModelTurnCursor, PluginStorageError> {
        let principal = &context.principal;
        let admission = context.admission_id.to_string();
        let lease = context.atomic_lease_id.to_string();
        macro_rules! register_sql {
            ($pool:expr, $lock:literal, $pg:expr, $expected:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage_error)?;
                sqlx::query($lock).execute(&mut *tx).await.map_err(storage_error)?;
                let epoch_sql = if $pg { "SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE" } else { "SELECT epoch FROM prompt_admission_epoch WHERE id=1" };
                let epoch: i64 = sqlx::query_scalar(epoch_sql).fetch_one(&mut *tx).await.map_err(storage_error)?;
                if $pg {
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))").bind(principal).bind(&admission).execute(&mut *tx).await.map_err(storage_error)?;
                }
                let row: Option<(Option<String>, bool)> = sqlx::query_as(if $pg { "SELECT g.model_turn_cursor, g.branched FROM vendor_atomic_lineages g JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id WHERE g.principal=$1 AND g.admission_id=$2 AND g.history_epoch=$3 AND l.lease_id=$4 AND l.expires_at>to_timestamp($5::bigint/1000.0)" } else { "SELECT g.model_turn_cursor, g.branched FROM vendor_atomic_lineages g JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id WHERE g.principal=$1 AND g.admission_id=$2 AND g.history_epoch=$3 AND l.lease_id=$4 AND l.expires_at_ms>$5" })
                    .bind(principal).bind(&admission).bind(epoch).bind(&lease).bind(chrono::Utc::now().timestamp_millis()).fetch_optional(&mut *tx).await.map_err(storage_error)?;
                let (encoded, branched) = row.ok_or(PluginStorageError::StaleOperation)?;
                let previous: Option<ModelTurnCursor> = encoded.as_deref().map(serde_json::from_str).transpose().map_err(|_| PluginStorageError::Storage)?;
                let (mut cursor, changed) = update(previous)?;
                cursor.lineage_branched = branched;
                let expected: Option<&ModelTurnCursor> = $expected;
                if expected.is_some_and(|value| value != &cursor) {
                    return Err(PluginStorageError::Storage);
                }
                if changed {
                    let encoded = serde_json::to_string(&cursor).map_err(|_| PluginStorageError::Storage)?;
                    sqlx::query("UPDATE vendor_atomic_lineages SET model_turn_cursor=$3 WHERE principal=$1 AND admission_id=$2")
                        .bind(principal).bind(&admission).bind(encoded).execute(&mut *tx).await.map_err(storage_error)?;
                }
                tx.commit().await.map_err(storage_error)?;
                Ok::<ModelTurnCursor, PluginStorageError>(cursor)
            }};
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => register_sql!(
                pool,
                "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                false,
                None
            ),
            PluginStoreBackend::Postgres(pool) => register_sql!(
                pool,
                "SELECT pg_advisory_xact_lock_shared(7342179085017261)",
                true,
                None
            ),
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                let mut data = store.data.write().await;
                let key = (principal.to_owned(), admission.clone());
                let epoch = self.history_epoch().await?;
                if data.atomic_lineage_epochs.get(&key) != Some(&epoch)
                    || !data
                        .atomic_leases
                        .get(&(principal.to_owned(), admission.clone(), lease.clone()))
                        .is_some_and(|expiry| *expiry > chrono::Utc::now().timestamp_millis())
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                let (mut cursor, changed) = update(data.atomic_lineage_cursors.get(&key).cloned())?;
                cursor.lineage_branched = data
                    .atomic_lineage_branched
                    .get(&key)
                    .copied()
                    .unwrap_or(false);
                let pool = store
                    .history_pool
                    .read()
                    .expect("history pool lock poisoned")
                    .clone();
                if let Some(pool) = pool {
                    register_sql!(
                        pool,
                        "UPDATE vendor_atomic_revision SET revision=revision WHERE id=1",
                        false,
                        Some(&cursor)
                    )?;
                }
                if changed {
                    data.atomic_lineage_cursors.insert(key, cursor.clone());
                }
                Ok(cursor)
            }
        }
    }

    /// 只读查询当前原子谱系的模型轮游标（校验租约与历史 epoch，不获取写锁也不修改游标）。
    pub(crate) async fn read_model_turn_cursor(
        &self,
        context: &AtomicConversationContext,
    ) -> Result<Option<ModelTurnCursor>, PluginStorageError> {
        let principal = &context.principal;
        let admission = context.admission_id.as_str();
        let lease = context.atomic_lease_id.as_str();
        macro_rules! read_sql {
            ($pool:expr, $expiry:literal) => {{
                let row: Option<(Option<String>, bool)> = sqlx::query_as(concat!("SELECT g.model_turn_cursor, g.branched \
            FROM vendor_atomic_lineages g \
            JOIN vendor_atomic_leases l ON l.principal=g.principal AND l.admission_id=g.admission_id \
            JOIN prompt_admission_epoch e ON e.id=1 \
            WHERE g.principal=$1 AND g.admission_id=$2 AND g.history_epoch=e.epoch \
            AND l.lease_id=$3 AND ", $expiry))
                    .bind(principal)
                    .bind(admission)
                    .bind(lease)
                    .bind(chrono::Utc::now().timestamp_millis())
                    .fetch_optional($pool)
                    .await
                    .map_err(storage_error)?;
                let (encoded, branched) = row.ok_or(PluginStorageError::StaleOperation)?;
                let mut cursor: Option<ModelTurnCursor> = encoded
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| PluginStorageError::Storage)?;
                if let Some(cursor) = cursor.as_mut() {
                    cursor.lineage_branched = branched;
                }
                Ok::<Option<ModelTurnCursor>, PluginStorageError>(cursor)
            }};
        }
        match &self.backend {
            PluginStoreBackend::Sqlite(pool) => read_sql!(pool, "l.expires_at_ms>$4"),
            PluginStoreBackend::Postgres(pool) => {
                read_sql!(pool, "l.expires_at>to_timestamp($4::bigint/1000.0)")
            }
            #[cfg(any(test, feature = "test-support"))]
            PluginStoreBackend::Memory(store) => {
                // 先完成外部 SQLite 镜像与历史 epoch 的异步校验，避免持有内存读锁跨越 SQLite I/O。
                validate_memory_atomic_mirror(store, principal, admission, lease).await?;
                let epoch = self.history_epoch().await?;
                let data = store.data.read().await;
                let key = (principal.to_owned(), admission.to_owned());
                if data.atomic_lineage_epochs.get(&key) != Some(&epoch)
                    || !data
                        .atomic_leases
                        .get(&(principal.to_owned(), admission.to_owned(), lease.to_owned()))
                        .is_some_and(|expiry| *expiry > chrono::Utc::now().timestamp_millis())
                {
                    return Err(PluginStorageError::StaleOperation);
                }
                let mut cursor = data.atomic_lineage_cursors.get(&key).cloned();
                if let Some(cursor) = cursor.as_mut() {
                    cursor.lineage_branched = data
                        .atomic_lineage_branched
                        .get(&key)
                        .copied()
                        .unwrap_or(false);
                }
                Ok(cursor)
            }
        }
    }

    pub(crate) async fn register_model_turns_batch(
        &self,
        context: &AtomicConversationContext,
        turns: &[PendingModelTurn],
    ) -> Result<(), PluginStorageError> {
        if turns.is_empty() {
            return Ok(());
        }
        // 与单次登记共享锁、租约校验和镜像事务，只在整批成功后发布最终游标。
        self.update_model_turn_cursor(context, |previous| {
            ModelTurnCursor::apply_batch(previous, turns)
        })
        .await?;
        Ok(())
    }
}
