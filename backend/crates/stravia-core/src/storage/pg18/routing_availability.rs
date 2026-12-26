//! 一个副本一个刷新任务。先订阅再读初始快照，重连和广播溢出都重新对账。
use crate::provider_models::{
    ProviderModelPresence, ProviderModelSelectionPolicy, ProviderModelSourceKind,
    effective_availability,
};
use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};
use stravia_db::{DbPool, ListenStatus, PgNotifyHub, PgNotifySignal, map_sqlx_error};
use stravia_runtime_contract::{
    db::DbError,
    domain_view::ViewError,
    provider_availability::{
        CeProviderAvailabilityView, ModelAvailability, ProviderAvailability, Suspension,
    },
};
use tokio::{sync::broadcast::error::RecvError, task::JoinHandle, time::Instant};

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

struct Model {
    enabled: bool,
    windows: Vec<Suspension>,
}

struct Provider {
    state: ProviderAvailability,
    windows: Vec<Suspension>,
    models: HashMap<String, Model>,
}

type ProviderRow = (String, bool, bool, bool, Option<DateTime<Utc>>);
type ModelRow = (String, String, String, String, String, Option<String>);
type WindowRow = (String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>);

pub struct RoutingAvailabilityIndex(HashMap<String, Provider>);

impl RoutingAvailabilityIndex {
    async fn reload(pool: &DbPool) -> anyhow::Result<Self> {
        let mut tx = pool.primary().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let providers: Vec<ProviderRow> = sqlx::query_as(
            "SELECT p.id,p.is_enabled,p.credential_status='invalid',coalesce(h.held,false),l.backoff_until
             FROM providers p LEFT JOIN provider_account_holds h ON h.provider_id=p.id
             LEFT JOIN provider_allowance_latest l ON l.provider_id=p.id"
        ).fetch_all(&mut *tx).await?;
        let models: Vec<ModelRow> = sqlx::query_as(
            "SELECT provider_id,model_id,selection_policy,source_kind,presence,lifecycle_status FROM provider_models"
        ).fetch_all(&mut *tx).await?;
        let windows: Vec<WindowRow> = sqlx::query_as(
            "SELECT provider_id,model_id,lower(effective_range),upper(effective_range)
             FROM provider_allowance_suspensions WHERE suspended AND (upper_inf(effective_range) OR upper(effective_range)>now())"
        ).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut index = HashMap::with_capacity(providers.len());
        for (id, enabled, credential_invalid, account_held, refresh_backoff_until) in providers {
            index.insert(
                id,
                Provider {
                    state: ProviderAvailability {
                        enabled,
                        credential_invalid,
                        account_held,
                        refresh_backoff_until,
                        suspension: None,
                        model: None,
                    },
                    windows: Vec::new(),
                    models: HashMap::new(),
                },
            );
        }
        for (id, model, policy, source, presence, lifecycle) in models {
            let enabled = effective_availability(
                ProviderModelSelectionPolicy::from_str(&policy)?,
                ProviderModelSourceKind::from_str(&source)?,
                ProviderModelPresence::from_str(&presence)?,
                lifecycle.as_deref(),
            );
            index
                .get_mut(&id)
                .ok_or_else(|| anyhow::anyhow!("missing model provider"))?
                .models
                .insert(
                    model,
                    Model {
                        enabled,
                        windows: Vec::new(),
                    },
                );
        }
        for (id, model, start, end) in windows {
            let provider = index
                .get_mut(&id)
                .ok_or_else(|| anyhow::anyhow!("missing suspension provider"))?;
            let target = match model {
                None => &mut provider.windows,
                Some(model) => {
                    &mut provider
                        .models
                        .get_mut(&model)
                        .ok_or_else(|| anyhow::anyhow!("missing suspended model"))?
                        .windows
                }
            };
            target.push(Suspension { start, end });
        }
        Ok(Self(index))
    }

    /// 暂停按半开区间实时判断，跨过起止时间无需等下一条通知。
    pub fn at(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<ProviderAvailability> {
        let provider = self.0.get(provider_id)?;
        let active =
            |windows: &[Suspension]| windows.iter().copied().find(|window| window.contains(now));
        let mut state = provider.state;
        state.refresh_backoff_until = state.refresh_backoff_until.filter(|until| *until > now);
        state.suspension = active(&provider.windows);
        if let Some(id) = model_id {
            let model = provider.models.get(id)?;
            state.model = Some(ModelAvailability {
                enabled: model.enabled,
                suspension: active(&model.windows),
            });
        }
        Some(state)
    }
}

pub struct RoutingAvailability {
    index: Arc<ArcSwap<RoutingAvailabilityIndex>>,
    task: JoinHandle<()>,
}

impl RoutingAvailability {
    pub async fn attach(pool: DbPool, hub: &Arc<PgNotifyHub>) -> anyhow::Result<Self> {
        let mut events = hub.subscribe();
        let mut healthy = hub.listen(AVAILABILITY_CHANNEL).await? == ListenStatus::Active;
        let index = Arc::new(ArcSwap::from_pointee(
            RoutingAvailabilityIndex::reload(&pool).await?,
        ));
        let destination = index.clone();
        let hub = Arc::downgrade(hub);
        let task = tokio::spawn(async move {
            let mut closed = false;
            let mut deadline = Instant::now() + if healthy { RECONCILE } else { DEGRADED };
            let mut pending = false;
            loop {
                tokio::select! {
                    biased;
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
                            Err(RecvError::Lagged(_)) => healthy = hub.upgrade().is_some_and(|h|h.is_healthy()),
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
        Ok(Self { index, task })
    }

    /// 一次调度的所有目标共用一个版本；只传出独立 Arc，不让 Guard 跨越 await。
    pub fn snapshot(&self) -> Arc<RoutingAvailabilityIndex> {
        self.index.load_full()
    }
}

impl Drop for RoutingAvailability {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl CeProviderAvailabilityView for RoutingAvailability {
    fn availability(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
    ) -> Result<Option<ProviderAvailability>, ViewError> {
        if provider_id.trim().is_empty() || model_id.is_some_and(|id| id.trim().is_empty()) {
            return Err(ViewError::InvalidInput("blank provider or model ID".into()));
        }
        Ok(self.index.load().at(provider_id, model_id, Utc::now()))
    }
}
