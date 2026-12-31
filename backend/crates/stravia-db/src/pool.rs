//! PostgreSQL 18 统一并发连接池与双通道封装（`primary` / `direct` / `listen_url`）。
//!
//! 彻底告别历史 `connect_with_serial_writer` 单写连接串行化模型：主池为全并发多连接池，
//! 当配置了 `direct_url` 时按需建立独立轻量直连池承接迁移、咨询锁与维护任务。

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 对实际调用点计时，不把事务启动、SQL 执行和 Tokio 队列混算成池等待。
/// 桶 0 为 <1 µs，桶 n 为 [2^(n-1), 2^n) µs，末桶包含溢出。
pub struct WaitHistogram {
    phase: &'static str,
    buckets: [AtomicU64; 27],
}

pub static PG_ACQUIRE: WaitHistogram = WaitHistogram::new("pg.acquire");
pub static PG_FIRST_ROW: WaitHistogram = WaitHistogram::new("pg.member_first_row");
pub static INDEX_QUEUE: WaitHistogram = WaitHistogram::new("history_index.blocking_queue");

impl WaitHistogram {
    const fn new(phase: &'static str) -> Self {
        Self {
            phase,
            buckets: [const { AtomicU64::new(0) }; 27],
        }
    }

    pub fn record_since(&self, start: Instant) {
        self.record(start.elapsed());
    }

    fn record(&self, elapsed: Duration) {
        let bucket = (u128::BITS - elapsed.as_micros().leading_zeros()) as usize;
        let bucket = bucket.min(self.buckets.len() - 1);
        let count = self.buckets[bucket].fetch_add(1, Ordering::Relaxed) + 1;
        // 热路径只累加；按桶指数采样累计值，不为每次请求产生日志。
        if count.is_power_of_two() {
            tracing::debug!(target: "stravia::perf", phase = self.phase, bucket, count, "wait_histogram");
        }
    }

    pub fn snapshot(&self) -> [u64; 27] {
        std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed))
    }
}

#[test]
fn waits_use_exclusive_microsecond_buckets() {
    let histogram = WaitHistogram::new("test");
    for micros in [0, 1, 2, 3, 4, u64::MAX] {
        histogram.record(Duration::from_micros(micros));
    }
    let counts = histogram.snapshot();
    assert_eq!(&counts[..4], &[1, 1, 2, 1]);
    assert_eq!(counts[26], 1);
    assert_eq!(counts.iter().sum::<u64>(), 6);
}

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbCapabilities, DbError};
use stravia_runtime_contract::domain_view::CeDomainViews;
use stravia_runtime_contract::replica_lease::ReplicaLeaseRegistration;

use crate::capabilities::probe_capabilities;
use crate::config::PgPoolConfig;
use crate::domain_views::PgCeDomainViews;
use crate::extension_tx::{PgExtensionTx, map_sqlx_error};
use crate::notify::PgNotifyHub;
use crate::replica_lease::PgReplicaLease;

/// PostgreSQL 18 统一连接池门面。
#[derive(Clone)]
pub struct DbPool {
    primary: PgPool,
    direct: Option<PgPool>,
    config: PgPoolConfig,
}

impl DbPool {
    /// 按 [`PgPoolConfig`] 校验并建立主连接池及（按需）独立直连池。
    pub async fn connect(config: PgPoolConfig) -> Result<Self, DbError> {
        config.validate()?;

        let primary = build_pool(
            config.effective_database_url(),
            config.max_connections,
            config.min_connections,
            &config,
            &config.application_name,
        )
        .await?;

        let direct = if config.has_dedicated_direct_url() {
            let direct_app = format!("{}-direct", config.application_name);
            let direct_min = config.direct_max_connections.min(1);
            Some(
                build_pool(
                    config.effective_direct_url(),
                    config.direct_max_connections,
                    direct_min,
                    &config,
                    &direct_app,
                )
                .await?,
            )
        } else {
            None
        };

        Ok(Self {
            primary,
            direct,
            config,
        })
    }

    /// 业务主并发连接池（常规 OLTP 读写）。
    pub fn primary(&self) -> &PgPool {
        &self.primary
    }

    /// 迁移、会话级咨询锁与运维操作直连池（未配置独立 `direct_url` 时回退主池）。
    pub fn direct(&self) -> &PgPool {
        self.direct.as_ref().unwrap_or(&self.primary)
    }

    /// 是否实际启用了独立直连池（而非与主池共享）。
    pub fn has_dedicated_direct_pool(&self) -> bool {
        self.direct.is_some()
    }

    /// `PgNotifyHub` 使用的实际监听连接串（`listen_url` -> `direct_url` -> `database_url`）。
    pub fn listen_url(&self) -> &str {
        self.config.effective_listen_url()
    }

    pub fn config(&self) -> &PgPoolConfig {
        &self.config
    }

    /// 在直连池上只读核对完整 CE 迁移账本，调用方先确认账本存在。
    pub async fn check_ce_migrations_applied(&self) -> Result<bool, DbError> {
        let mut conn = self.direct().acquire().await.map_err(map_sqlx_error)?;
        crate::baseline::check_ce_migrations_applied(&mut conn).await
    }

    /// 在直连池上只读探测 PG 18 能力与 5 项官方 contrib 可用性。
    pub async fn capabilities(&self) -> Result<DbCapabilities, DbError> {
        probe_capabilities(self.direct(), self.config.profile.is_embedded_sidecar()).await
    }

    /// 在主业务连接池上开启中性事务句柄（实现 [`stravia_runtime_contract::db::ExtensionTx`]）。
    pub async fn begin_tx(&self) -> Result<PgExtensionTx<'static>, DbError> {
        let tx = self.primary.begin().await.map_err(map_sqlx_error)?;
        Ok(PgExtensionTx::new(tx))
    }

    /// 在直连池上开启中性事务句柄。
    pub async fn begin_direct_tx(&self) -> Result<PgExtensionTx<'static>, DbError> {
        let tx = self.direct().begin().await.map_err(map_sqlx_error)?;
        Ok(PgExtensionTx::new(tx))
    }

    /// 启动独立长连接 [`PgNotifyHub`]（走 `effective_listen_url()`，不占用主业务池，自动附加 `-listen` 应用名）。
    pub async fn connect_notify_hub(&self) -> Result<PgNotifyHub, DbError> {
        let listen_app = format!("{}-listen", self.config.application_name);
        PgNotifyHub::connect_with_app_name(self.listen_url(), &listen_app).await
    }

    /// 构造基于本连接池的 4 个社区版只读领域视图实现。
    pub fn pg_domain_views(&self) -> PgCeDomainViews {
        PgCeDomainViews::new(self.primary.clone())
    }

    /// 构造打包好的 [`CeDomainViews`] 供宿主注入扩展。
    pub fn domain_views(&self) -> CeDomainViews {
        self.pg_domain_views().into_domain_views()
    }

    /// 构造基于社区版 `replica_leases` 表的统一副本租约管理器。
    pub fn replica_lease(&self, registration: ReplicaLeaseRegistration) -> PgReplicaLease {
        PgReplicaLease::new(self.primary.clone(), registration)
    }

    /// 优雅关闭全部底层连接池。
    pub async fn close(&self) {
        self.primary.close().await;
        if let Some(direct) = &self.direct {
            direct.close().await;
        }
    }
}

async fn build_pool(
    url: &str,
    max_connections: u32,
    min_connections: u32,
    config: &PgPoolConfig,
    application_name: &str,
) -> Result<PgPool, DbError> {
    let connect_options = PgConnectOptions::from_str(url.trim())
        .map_err(|err| DbError::Connection(format!("invalid PostgreSQL connect options: {err}")))?
        .application_name(application_name)
        .statement_cache_capacity(config.statement_cache_capacity);

    PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(min_connections)
        .acquire_timeout(config.acquire_timeout())
        .idle_timeout(config.idle_timeout())
        .max_lifetime(config.max_lifetime())
        .connect_with(connect_options)
        .await
        .map_err(map_sqlx_error)
}
