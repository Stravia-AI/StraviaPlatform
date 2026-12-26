//! 一个副本一个刷新任务。先订阅再读初始快照，重连和广播溢出都重新对账。
use crate::provider_models::{
    ModelCost, ModelIndex, NewProviderModelRecord, ProviderModelMetadata, ProviderModelRecord,
    SnapshotState,
};
use arc_swap::ArcSwap;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};
use stravia_db::{DbPool, ListenStatus, PgNotifyHub, PgNotifySignal, map_sqlx_error};
use stravia_runtime_contract::{
    db::{DbError, DbRow, DbValue, ExtensionTx},
    domain_view::ViewError,
    provider_availability::{
        CeProviderAvailabilityView, ModelAvailability, ProviderAvailability, Suspension,
    },
};
use tokio::{sync::broadcast::error::RecvError, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

pub const AVAILABILITY_CHANNEL: &str = "stravia_routing_availability";
const DEGRADED: Duration = Duration::from_millis(200);
const RECONCILE: Duration = Duration::from_secs(30);
const COALESCE: Duration = Duration::from_millis(15);

/// 与变更共用事务，提交才可见。固定版本信号不携带业务数据或可变长度 ID。
pub async fn publish_availability_changed(
    connection: &mut super::Connection,
) -> Result<(), DbError> {
    sqlx::query("SELECT pg_notify($1, '1')")
        .bind(AVAILABILITY_CHANNEL)
        .execute(connection)
        .await
        .map_err(map_sqlx_error)?;
    Ok(())
}

// 同一语句保证 READ COMMITTED 下的事务精读也只观察一个版本。分别聚合以免模型与暂停窗口相乘。
const PROJECTION:&str="WITH t AS (SELECT clock_timestamp() AS ts)
    SELECT t.ts,p.id,p.vendor,p.is_enabled,p.credential_status='invalid' AS invalid,p.guarded_allowance_keys,
           coalesce(h.held,false) AS held,CASE WHEN h.held THEN h.reason END AS reason,l.backoff_until,
           coalesce((SELECT jsonb_agg(jsonb_build_array(model_id,source_kind,presence,selection_policy,lifecycle_status,
                         jsonb_build_object('modalities',metadata_json->'modalities','cost',metadata_json->'cost',
                                            'selector',metadata_json->'selector','capabilities',metadata_json->'capabilities')))
                     FROM provider_models WHERE provider_id=p.id),'[]') AS models,
           coalesce((SELECT jsonb_agg(jsonb_build_array(model_id,lower(effective_range),upper(effective_range),
                                                        triggered_keys,earliest_reset_at))
                     FROM provider_allowance_suspensions WHERE provider_id=p.id AND suspended
                       AND (upper_inf(effective_range) OR upper(effective_range)>t.ts)),'[]') AS windows
    FROM t CROSS JOIN providers p LEFT JOIN provider_account_holds h ON h.provider_id=p.id
    LEFT JOIN provider_allowance_latest l ON l.provider_id=p.id WHERE $1::text IS NULL OR p.id=$1";

type ModelRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    ProviderModelMetadata,
);
type WindowRow = (
    Option<String>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Vec<String>,
    Option<DateTime<Utc>>,
);
struct Provider {
    state: ProviderAvailability,
    vendor: Option<String>,
    aliases: ModelIndex,
    models: HashMap<String, RoutingModel>,
    windows: Vec<Suspension>,
    model_windows: HashMap<String, Vec<Suspension>>,
}

pub(crate) struct RoutingModel {
    pub record: ProviderModelRecord,
    pub cost: Option<Arc<ModelCost>>,
}

impl Provider {
    fn model(&self, id: &str) -> Option<&RoutingModel> {
        // 规范 ID 热路径只借用；非规范 ID 复用完整候选集的别名消歧规则。
        self.models
            .get(id)
            .or_else(|| self.models.get(&self.aliases.find(id)?.model_id))
    }

    fn decode(row: &DbRow) -> anyhow::Result<Self> {
        let mut records = Vec::new();
        let rows = Vec::<ModelRow>::deserialize(row.get_json("models")?)?;
        let mut models = HashMap::with_capacity(rows.len());
        for (model_id, source, presence, policy, status, mut metadata) in rows {
            let mut record = NewProviderModelRecord {
                provider_id: row.get_str("id")?.into(),
                model_id,
                source_kind: source.parse()?,
                snapshot_state: SnapshotState::Unregistered,
                source_metadata: None,
                metadata_source_provider_id: None,
                presence: presence.parse()?,
                selection_policy: policy.parse()?,
                metadata: ProviderModelMetadata::default(),
            }
            .into_record(String::new());
            records.push(record.clone());
            metadata.status = status;
            let cost = metadata.cost.take().map(Arc::new);
            record.metadata = metadata;
            models.insert(record.model_id.clone(), RoutingModel { record, cost });
        }
        let mut windows = Vec::new();
        let mut model_windows = HashMap::<String, Vec<Suspension>>::new();
        for (id, start, end, keys, earliest_reset_at) in
            Vec::<WindowRow>::deserialize(row.get_json("windows")?)?
        {
            let target = match id {
                Some(id) => model_windows.entry(id).or_default(),
                None => &mut windows,
            };
            target.push(Suspension {
                start,
                end,
                triggered_keys: keys.into(),
                earliest_reset_at,
            });
        }
        Ok(Self {
            state: ProviderAvailability {
                enabled: row.get_bool("is_enabled")?,
                credential_invalid: row.get_bool("invalid")?,
                account_held: row.get_bool("held")?,
                hold_reason: row.get_opt_str("reason")?.map(Arc::from),
                guarded_allowance_keys: row.get_text_array("guarded_allowance_keys")?.into(),
                refresh_backoff_until: row.get_opt_timestamptz("backoff_until")?,
                suspension: None,
                model: None,
            },
            windows,
            model_windows,
            vendor: row.get_opt_str("vendor")?.map(str::to_owned),
            aliases: ModelIndex::new(records),
            models,
        })
    }
}

pub struct RoutingAvailabilityIndex {
    providers: HashMap<String, Provider>,
    db_now: Option<DateTime<Utc>>,
    captured_at: Instant,
}

impl std::fmt::Debug for RoutingAvailabilityIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingAvailabilityIndex")
            .field("provider_count", &self.providers.len())
            .finish_non_exhaustive()
    }
}

impl RoutingAvailabilityIndex {
    async fn read(tx: &mut dyn ExtensionTx, id: Option<&str>) -> Result<Self, ViewError> {
        let rows = tx
            .fetch_all(PROJECTION, &[id.map_or(DbValue::Null, DbValue::text)])
            .await?;
        let captured_at = Instant::now();
        let db_now = rows
            .first()
            .map(|row| row.get_timestamptz("ts"))
            .transpose()?;
        let mut providers = HashMap::with_capacity(rows.len());
        for row in rows {
            let provider =
                Provider::decode(&row).map_err(|e| ViewError::Database(e.to_string()))?;
            providers.insert(row.get_str("id")?.to_owned(), provider);
        }
        Ok(Self {
            providers,
            db_now,
            captured_at,
        })
    }

    async fn reload(pool: &DbPool) -> Result<Self, ViewError> {
        let mut tx = pool.begin_tx().await?;
        let next = Self::read(&mut tx, None).await?;
        tx.commit().await?;
        Ok(next)
    }

    pub(crate) fn vendor(&self, provider: &str) -> Option<&str> {
        self.providers.get(provider)?.vendor.as_deref()
    }

    pub(crate) fn model(&self, provider: &str, id: &str) -> Option<&RoutingModel> {
        self.providers.get(provider)?.model(id)
    }

    pub(crate) fn model_suspended(&self, provider: &str, canonical: &str) -> bool {
        self.providers
            .get(provider)
            .and_then(|p| p.model_windows.get(canonical))
            .is_some_and(|windows| {
                self.now()
                    .is_some_and(|now| windows.iter().any(|w| w.contains(now)))
            })
    }

    fn now(&self) -> Option<DateTime<Utc>> {
        Some(self.db_now? + TimeDelta::from_std(self.captured_at.elapsed()).ok()?)
    }

    /// 数据库时钟与单调经过时间共同决定区间边界，不使用副本墙钟。
    pub fn at(&self, provider_id: &str, model_id: Option<&str>) -> Option<ProviderAvailability> {
        let provider = self.providers.get(provider_id)?;
        let now = self.now()?;
        let active =
            |windows: &[Suspension]| windows.iter().find(|window| window.contains(now)).cloned();
        let mut state = provider.state.clone();
        state.refresh_backoff_until = state.refresh_backoff_until.filter(|until| *until > now);
        state.suspension = active(&provider.windows);
        if let Some(id) = model_id {
            let record = &provider.model(id)?.record;
            state.model = Some(ModelAvailability {
                enabled: record.effective_available(),
                suspension: provider
                    .model_windows
                    .get(&record.model_id)
                    .and_then(|windows| active(windows)),
                model_id: record.model_id.clone(),
            });
        }
        Some(state)
    }
}

pub struct RoutingAvailability {
    index: Arc<ArcSwap<RoutingAvailabilityIndex>>,
    task: JoinHandle<()>,
    stop: CancellationToken,
    hub: Weak<PgNotifyHub>,
}

impl RoutingAvailability {
    /// 每个 Hub 只挂一个本频道的索引，由该实例持有频道订阅的生命周期。
    pub async fn attach(pool: DbPool, hub: &Arc<PgNotifyHub>) -> anyhow::Result<Self> {
        let mut events = hub.subscribe();
        let mut healthy = hub.listen(AVAILABILITY_CHANNEL).await? == ListenStatus::Active;
        let initial = match RoutingAvailabilityIndex::reload(&pool).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if let Err(cleanup) = hub.unlisten(AVAILABILITY_CHANNEL).await {
                    tracing::warn!(%cleanup,"availability subscription cleanup failed");
                }
                return Err(error.into());
            }
        };
        let index = Arc::new(ArcSwap::from_pointee(initial));
        let destination = index.clone();
        let listener = Arc::downgrade(hub);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            let mut closed = false;
            let mut deadline = Instant::now() + if healthy { RECONCILE } else { DEGRADED };
            let mut pending = false;
            loop {
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => break,
                    () = tokio::time::sleep_until(deadline) => {
                        pending = false;
                        let interval = match RoutingAvailabilityIndex::reload(&pool).await {
                            Ok(next) => {
                                destination.store(Arc::new(next));
                                if healthy { RECONCILE } else { DEGRADED }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "routing availability refresh failed");
                                DEGRADED
                            }
                        };
                        deadline = Instant::now() + interval;
                    }
                    signal = events.recv(), if !closed => {
                        match signal {
                            Ok(PgNotifySignal::Message(event)) if event.channel != AVAILABILITY_CHANNEL => continue,
                            Ok(PgNotifySignal::Message(_)) => (),
                            Ok(PgNotifySignal::Disconnected) => healthy = false,
                            Ok(PgNotifySignal::Reconnected) => healthy = true,
                            Err(RecvError::Lagged(_)) => healthy = listener.upgrade().is_some_and(|h|h.is_healthy()),
                            Err(RecvError::Closed) => { closed = true; healthy = false; }
                        }
                        // 首条信号确定截止时间，持续写入不能把刷新无限推迟。
                        if !pending {
                            deadline = deadline.min(Instant::now()+COALESCE);
                            pending = true;
                        }
                    }
                }
            }
        });
        Ok(Self {
            index,
            task,
            stop,
            hub: Arc::downgrade(hub),
        })
    }

    /// 一次调度的所有目标共用一个版本；只传出独立 Arc，不让 Guard 跨越 await。
    pub fn snapshot(&self) -> Arc<RoutingAvailabilityIndex> {
        self.index.load_full()
    }

    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        self.stop.cancel();
        let joined = (&mut self.task).await;
        if let Some(hub) = self.hub.upgrade() {
            hub.unlisten(AVAILABILITY_CHANNEL).await?;
        }
        joined?;
        Ok(())
    }
}

impl Drop for RoutingAvailability {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn validate(provider_id: &str, model_id: Option<&str>) -> Result<(), ViewError> {
    if provider_id.trim().is_empty() || model_id.is_some_and(|id| id.trim().is_empty()) {
        return Err(ViewError::InvalidInput("blank provider or model ID".into()));
    }
    Ok(())
}

#[async_trait::async_trait]
impl CeProviderAvailabilityView for RoutingAvailability {
    fn availability(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError> {
        validate(provider_id, model_id)?;
        Ok(self.index.load().at(provider_id, model_id))
    }
    async fn availability_in_tx(
        &self,
        tx: &mut dyn ExtensionTx,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError> {
        validate(provider_id, model_id)?;
        Ok(RoutingAvailabilityIndex::read(tx, Some(provider_id))
            .await?
            .at(provider_id, model_id))
    }
}
