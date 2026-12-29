use super::*;
use crate::plugin::network::VendorNetworkConfig;
use storage::pg18::routing_availability::RoutingAvailability;
use stravia_db::{ListenStatus, PgNotifyHub, PgNotifySignal};

struct EpochWatch {
    events: Option<tokio::sync::broadcast::Receiver<PgNotifySignal>>,
    healthy: bool,
}

impl EpochWatch {
    async fn next(&mut self, interval: Duration, hub: Option<&PgNotifyHub>) {
        use tokio::sync::broadcast::error::RecvError;
        let delay = if self.healthy {
            interval
        } else {
            interval.min(Duration::from_millis(200))
        };
        let deadline = tokio::time::Instant::now() + delay;
        let Some(events) = &mut self.events else {
            tokio::time::sleep_until(deadline).await;
            return;
        };
        // 其他频道的消息不能不断推迟兜底对账。
        loop {
            match tokio::time::timeout_at(deadline, events.recv()).await {
                Err(_) => return,
                Ok(Ok(PgNotifySignal::Message(event)))
                    if event.channel != crate::storage::CONFIG_EPOCH_KEY =>
                {
                    continue;
                }
                Ok(Ok(PgNotifySignal::Message(_))) => (),
                Ok(Ok(PgNotifySignal::Disconnected)) => self.healthy = false,
                Ok(Ok(PgNotifySignal::Reconnected)) => self.healthy = true,
                Ok(Err(RecvError::Lagged(_))) => {
                    self.healthy = hub.is_some_and(PgNotifyHub::is_healthy)
                }
                Ok(Err(RecvError::Closed)) => {
                    self.events = None;
                    self.healthy = false;
                }
            }
            return;
        }
    }
}

// 只有刷新任务会临时升级 Hub 的弱引用，先等待它完成退订再收回唯一所有权。
async fn close_notify_hub(hub: Arc<PgNotifyHub>) {
    match Arc::into_inner(hub) {
        Some(hub) => hub.shutdown().await,
        None => tracing::warn!("notify hub still shared after projection shutdown"),
    }
}

const CLIENT_INSTALLATION_ID_KEY: &str = "client_installation_id";

async fn load_client_installation_id(
    settings: &dyn storage::SettingsStore,
) -> anyhow::Result<Arc<str>> {
    let stored = match settings
        .get(CLIENT_INSTALLATION_ID_KEY)
        .await
        .context("failed to load client installation identity")?
    {
        Some(stored) => stored,
        None => {
            let candidate = uuid::Uuid::new_v4().to_string();
            settings
                .get_or_insert(CLIENT_INSTALLATION_ID_KEY, &candidate)
                .await
                .context("failed to create client installation identity")?
        }
    };
    let parsed = uuid::Uuid::parse_str(&stored).context("invalid client installation identity")?;
    anyhow::ensure!(
        parsed.to_string() == stored && !parsed.is_nil(),
        "invalid client installation identity"
    );
    Ok(Arc::from(stored))
}

const BACKGROUND_MARKETPLACE_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);

fn external_cache_url(config: &GatewayConfig) -> Option<&str> {
    config
        .cache
        .redis_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
}

async fn open_runtime_cache(
    config: &GatewayConfig,
    storage_kind: RuntimeStorageKind,
) -> anyhow::Result<crate::runtime_cache::RuntimeCache> {
    if storage_kind == RuntimeStorageKind::Postgres
        && let Some(url) = external_cache_url(config)
    {
        return crate::runtime_cache::RuntimeCache::redis(url, config.cache.capacity_bytes).await;
    }
    Ok(crate::runtime_cache::RuntimeCache::tinyufo(
        config.cache.capacity_bytes,
    ))
}

async fn open_storage_runtime(
    config: &GatewayConfig,
    host: Option<&dyn migrations::HostMigrations>,
) -> anyhow::Result<PersistenceRuntime> {
    crate::startup_progress::report("storage_connect", "Connecting to storage", 0, None);
    let root = crate::data_paths::resolve_data_dir(&config.data_dir)?;
    let paths = crate::data_paths::DataPaths::new(&root);
    paths.prepare()?;
    let diagnostics = paths.diagnostics();
    let storage: DynStorage = match config.storage.backend {
        StorageBackendKind::Sqlite => {
            let pool = if let Some(host) = host {
                migrations::migrate_sqlite_host(paths, host).await?;
                db::init_pool(&config.data_dir).await?
            } else {
                // 测试模板已含完整核心账本，不能在宿主预检之前写入。
                #[cfg(any(test, feature = "test-support"))]
                Box::pin(
                    crate::test_support::seed_missing_sqlite_database_if_test_cache_active(&paths),
                )
                .await;
                let pool = db::init_pool(&config.data_dir).await?;
                migrations::migrate_sqlite(&pool, Some(&diagnostics)).await?;
                pool
            };
            Arc::new(SqliteStorage::from_pool(pool))
        }
        StorageBackendKind::Postgres => {
            anyhow::ensure!(
                host.is_none(),
                "v1 host migrations cannot run on PostgreSQL v2"
            );
            let db = connect_pg_target(&config.storage.postgres).await?;
            let postgres_storage = Pg18DomainStore::new(db);
            postgres_storage.bootstrap().await?;
            Arc::new(postgres_storage)
        }
    };

    crate::startup_progress::report("storage_connect", "Checking storage health", 0, None);
    let health = storage.bootstrap().health().await?;
    if !health.can_connect {
        anyhow::bail!("selected storage backend is not reachable");
    }

    PersistenceRuntime::new(storage).await
}

impl PreparedGateway {
    /// 借用已初始化的存储，供宿主在启动后台任务前检查或创建管理员。
    pub fn storage(&self) -> &DynStorage {
        &self.runtime.storage
    }

    /// 借用已初始化并完成核心迁移的 SQLite 连接池（若当前后端为 SQLite）。
    pub fn sqlite_pool(&self) -> Option<&SqlitePool> {
        self.runtime.sqlite_pool()
    }

    /// 借用已初始化并完成核心迁移的 PostgreSQL 连接池（若当前后端为 PostgreSQL）。
    pub fn postgres_pool(&self) -> Option<&Pool<Postgres>> {
        self.runtime.postgres_pool()
    }

    /// 注入管理面运行时钩子（由 `stravia-admin` 提供）。
    pub fn admin_runtime(mut self, runtime: Arc<dyn crate::admin_seam::AdminRuntimeSeam>) -> Self {
        self.admin_runtime = Some(runtime);
        self
    }

    /// 服务端在接收请求前加载 PG 18 路由快照；SQLite 不建立监听连接。
    pub fn with_pg18_availability(mut self) -> Self {
        self.runtime.pg18_availability = true;
        self
    }

    /// 使用保留的配置与连接池启动 Gateway；初始化错误原样返回。
    /// 不重新连接、迁移数据库，也不把持久存储当作内存存储装配。
    pub async fn start(self) -> anyhow::Result<Gateway> {
        self.start_with_extensions(Vec::new()).await
    }

    /// 按注册顺序独立安装各扩展，与 GatewayBuilder 共用单值槽冲突检查。
    pub async fn start_with_extensions(
        self,
        extensions: Vec<Arc<dyn GatewayExtension>>,
    ) -> anyhow::Result<Gateway> {
        self.start_configured(builder::ExtensionSetup::new(extensions))
            .await
    }

    pub(super) async fn start_configured(
        self,
        setup: builder::ExtensionSetup,
    ) -> anyhow::Result<Gateway> {
        Box::pin(Gateway::from_persistence(
            self.config,
            self.runtime,
            None,
            setup,
            self.admin_runtime,
        ))
        .await
    }
}

impl Gateway {
    /// v2 宿主在接收请求前注入同库的路由投影并持有 Hub；Gateway 负责停机退订。
    /// v1 的 PostgreSQL 版本号不能作为启用 v2 表结构的依据。
    pub fn attach_pg18_availability(
        &self,
        projection: Arc<storage::pg18::routing_availability::RoutingAvailability>,
    ) -> anyhow::Result<()> {
        self.register_pg18_availability(&projection)?;
        let cancellation = self.shutdown_token();
        // 最后一个 Gateway 被丢弃时生命周期会 abort 任务，守卫须在首次 poll 前就已存在。
        let guard = projection.stop_on_drop();
        self.lifecycle.spawn(async move {
            let _guard = guard;
            cancellation.cancelled().await;
            if let Err(error) = projection.shutdown().await {
                tracing::warn!(%error, "routing availability shutdown failed");
            }
        });
        Ok(())
    }

    fn register_pg18_availability(
        &self,
        projection: &Arc<RoutingAvailability>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.storage_kind == RuntimeStorageKind::Postgres,
            "PG 18 projection requires PostgreSQL storage"
        );
        anyhow::ensure!(
            !self.shutdown_token().is_cancelled(),
            "Gateway is shutting down"
        );
        self.route_policy_state
            .attach_pg18_availability(projection.clone())
    }

    async fn connect_pg18_updates(
        &self,
        pool: &stravia_db::DbPool,
        watch: &mut EpochWatch,
    ) -> anyhow::Result<(Arc<PgNotifyHub>, Arc<RoutingAvailability>)> {
        let hub = Arc::new(pool.connect_notify_hub().await?);
        let result = async {
            if !self.config.config_poll_interval.is_zero() {
                watch.events = Some(hub.subscribe());
                watch.healthy =
                    hub.listen(crate::storage::CONFIG_EPOCH_KEY).await? == ListenStatus::Active;
            }
            let projection = Arc::new(RoutingAvailability::attach(pool.clone(), &hub).await?);
            if let Err(error) = self.register_pg18_availability(&projection) {
                if let Err(cleanup) = projection.shutdown().await {
                    tracing::warn!(%cleanup, "routing availability shutdown failed");
                }
                return Err(error);
            }
            Ok(projection)
        }
        .await;
        match result {
            Ok(projection) => Ok((hub, projection)),
            Err(error) => {
                close_notify_hub(hub).await;
                Err(error)
            }
        }
    }

    /// 使用与启动相同的版本和旧库检查探测主连接与直连，不执行迁移。
    pub async fn check_postgres_storage(config: &SqlStorageConfig) -> anyhow::Result<()> {
        connect_pg_target(config).await?.close().await;
        Ok(())
    }

    /// 检查配置所需的运行时缓存，不执行 SQL 迁移或启动后台任务。
    /// SQLite 和未指定外部缓存的 PostgreSQL 使用进程内缓存；指定的 Valkey / Redis-compatible
    /// 地址或连接无效时返回脱敏错误，不静默降级。
    pub async fn check_runtime_cache(config: &GatewayConfig) -> anyhow::Result<()> {
        if config.storage.backend == StorageBackendKind::Postgres {
            open_runtime_cache(config, RuntimeStorageKind::Postgres)
                .await?
                .shutdown()
                .await;
        }
        Ok(())
    }

    /// 准备配置指定的存储，执行迁移并检查连接，不启动 Gateway 后台任务。
    /// SQLite 会按需创建数据目录和数据库；连接、迁移或健康检查失败时返回错误。
    /// 返回值保留配置与连接池，可通过 `PreparedGateway::start` 继续启动。
    pub async fn prepare(config: GatewayConfig) -> anyhow::Result<PreparedGateway> {
        Self::prepare_with_migrations(config, None).await
    }

    /// 以 config 打开存储，返回完成迁移与健康检查、未启动后台任务的网关。
    /// host 为 None 时只升级核心；否则在同一互斥区先验证两账再依次应用。
    /// 打开、预检、升级或健康检查失败时返回错误；已提交的迁移不会跨阶段回滚。
    pub async fn prepare_with_migrations(
        mut config: GatewayConfig,
        host: Option<&dyn migrations::HostMigrations>,
    ) -> anyhow::Result<PreparedGateway> {
        config.validate_instance_window_mode()?;
        config.data_dir = crate::data_paths::resolve_data_dir(&config.data_dir)?;
        let runtime = Box::pin(open_storage_runtime(&config, host)).await?;
        Ok(PreparedGateway {
            config,
            runtime,
            admin_runtime: None,
        })
    }

    pub fn builder(config: GatewayConfig) -> GatewayBuilder {
        GatewayBuilder::new(config)
    }

    /// 返回当前 Gateway 的停机取消子令牌，供传输层长连接与流式端点协作排空。
    /// 父令牌在 `request_shutdown` / `shutdown` 时触发；取消子令牌不影响 Gateway 本身。
    pub fn shutdown_token(&self) -> stravia_runtime_contract::CancellationToken {
        self.lifecycle.cancellation.child_token()
    }

    /// 请求后台任务与长连接订阅协作停止，不关闭观测写入与缓存，确保排空中的请求仍能落盘。
    /// 宿主停止接收请求后调用，排空请求后仍须等待 `shutdown` 完成清理。
    pub fn request_shutdown(&self) {
        self.lifecycle.cancellation.cancel();
        self.instance_window.request_shutdown();
        self.observation.close_subscriptions();
        self.worker_control_plane.request_shutdown();
    }

    #[cfg(test)]
    pub(crate) async fn stop_background_tasks_for_test(&self) {
        // 实调用验证必须先排空空实例的维护任务，再导入真实凭据；不关闭请求使用的观测与缓存。
        self.lifecycle.shutdown().await;
    }

    pub async fn shutdown(&self) {
        self.worker_control_plane
            .broadcast_server_going_away(1000, Some("platform gateway shutting down".to_owned()))
            .await;
        self.worker_control_plane.flush_pending_telemetry().await;
        self.lifecycle.shutdown().await;
        self.instance_window.shutdown().await;
        self.observation.shutdown().await;
        if let Some(lease) = &self.gateway_lease {
            use stravia_runtime_contract::replica_lease::ReplicaLease;
            if let Err(error) = lease.release().await {
                tracing::warn!(?error, "gateway replica lease release failed");
            }
        }
        self.runtime_cache.shutdown().await;
    }

    pub async fn new(config: GatewayConfig) -> anyhow::Result<Self> {
        crate::content_store::install_native_sha256();
        Self::prepare(config).await?.start().await
    }

    pub async fn from_storage(config: GatewayConfig, storage: DynStorage) -> anyhow::Result<Self> {
        Self::from_storage_with_admin(config, storage, None).await
    }

    pub async fn from_storage_with_admin(
        config: GatewayConfig,
        storage: DynStorage,
        admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
    ) -> anyhow::Result<Self> {
        crate::content_store::install_native_sha256();
        Box::pin(Self::from_persistence(
            config,
            PersistenceRuntime::new(storage).await?,
            None,
            builder::ExtensionSetup::default(),
            admin_runtime,
        ))
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn from_storage_with_vendor_network(
        config: GatewayConfig,
        storage: DynStorage,
        network: VendorNetworkConfig,
        admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
    ) -> anyhow::Result<Self> {
        Box::pin(Self::from_persistence(
            config,
            PersistenceRuntime::new(storage).await?,
            Some(network),
            builder::ExtensionSetup::default(),
            admin_runtime,
        ))
        .await
    }

    async fn from_persistence(
        mut config: GatewayConfig,
        persistence: PersistenceRuntime,
        vendor_network: Option<VendorNetworkConfig>,
        mut setup: builder::ExtensionSetup,
        admin_runtime: Option<Arc<dyn crate::admin_seam::AdminRuntimeSeam>>,
    ) -> anyhow::Result<Self> {
        let window_mode = config.instance_window_mode()?;
        let storage = Arc::clone(&persistence.storage);
        let storage_kind = persistence.kind;
        crate::startup_progress::report("gateway_initialize", "Initializing gateway", 0, None);
        config.data_dir = crate::data_paths::resolve_data_dir(&config.data_dir)?;
        let runtime_cache = open_runtime_cache(&config, storage_kind).await?;
        let paths = crate::data_paths::DataPaths::new(&config.data_dir);
        paths.prepare()?;
        crate::startup_progress::report(
            "gateway_initialize",
            "Initializing gateway services",
            0,
            None,
        );
        // 直连路径不继承环境或系统代理；显式代理使用独立客户端。
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        // Resolve networking before creating model-turn or background clones so
        // every consumer inherits the same trust, DNS and pool identities.
        let VendorNetworkConfig {
            shapes: vendor_shapes,
            resolver: vendor_resolver,
        } = match vendor_network {
            Some(network) => network,
            None => VendorNetworkConfig {
                shapes: Arc::new(
                    crate::plugin::network::shape::ShapeRegistry::builtin()
                        .context("failed to initialize vendor egress shapes")?,
                ),
                resolver: Arc::new(crate::plugin::network::transport::SystemResolver),
            },
        };
        let vendor_transport = Arc::new(crate::plugin::network::transport::VendorTransport::new());

        crate::startup_progress::report(
            "gateway_initialize",
            "Loading gateway configuration",
            0,
            None,
        );
        let client_installation_id = load_client_installation_id(storage.settings()).await?;
        let cli_history_cursors = Arc::new(
            crate::public_tools::history_cursor::HistoryCursors::load(storage.settings()).await?,
        );
        let instance_id =
            stravia_worker::load_instance_id(storage.settings(), &client_installation_id).await?;
        // RuntimeConfig 还会缓存鉴权，不能跨副本复用它的单进程失效语义。
        // PG 保留 ArcSwap RouteCache + epoch 对账，v2 由 attach_pg18_availability
        // 额外挂接通知驱动的只读配置；v1 未挂接时保持权威读取。
        let storage = if storage_kind == RuntimeStorageKind::Postgres {
            storage
        } else {
            crate::runtime_config::RuntimeConfig::attach(storage).await?
        };
        storage.vendor_plugins().attach_volatile_store(
            crate::plugin::volatile_state::VolatileStore::for_installation(&client_installation_id),
        );
        // 先读取代际再装载路由；启动末尾接通 LISTEN 后立即对账，覆盖装载窗口内的提交。
        let local_pg_epoch = if storage_kind == RuntimeStorageKind::Postgres
            && (persistence.pg18_availability || external_cache_url(&config).is_none())
            && !config.config_poll_interval.is_zero()
        {
            Some(
                storage
                    .settings()
                    .get(crate::storage::CONFIG_EPOCH_KEY)
                    .await?,
            )
        } else {
            None
        };
        let model_cache = Arc::new(ArcSwap::from_pointee(
            router::RouteCache::load(storage.routes()).await?,
        ));
        let rpm_setting = storage.settings().get(crate::rpm::SETTINGS_KEY).await?;
        let rpm_config = crate::rpm::RpmConfig::from_setting(rpm_setting.as_deref())?;
        let rpm_admission = crate::rpm::TargetAdmission::default();
        rpm_admission.configure(rpm_config);
        let provider_catalog = provider_catalog::ProviderCatalog::new(
            paths.catalog_root(),
            config.catalog_base_url.clone(),
        )?;
        let retention_setting = match storage.settings().get("log_retention_days").await {
            Ok(value) => value,
            Err(_) => {
                tracing::warn!("history retention setting unavailable; using the default");
                None
            }
        };
        let retention =
            crate::history_retention::HistoryRetention::from_setting(retention_setting.as_deref());
        let domains = persistence.domains(retention.clone(), &paths);
        let sql_turn_chains = domains.turn_chains;
        let history_content = sql_turn_chains.content_gc();
        let turn_chains: Arc<dyn stravia_runtime_contract::turn_chain::TurnChainStore> =
            Arc::clone(&sql_turn_chains) as _;
        let history_markers = domains.history_markers;
        let gateway_lease = persistence.db().map(|pool| {
            use stravia_runtime_contract::replica_lease::{ReplicaLeaseRegistration, ReplicaRole};
            pool.replica_lease(ReplicaLeaseRegistration::new(
                stravia_observation::replica_id().to_owned(),
                ReplicaRole::Gateway,
            ))
        });
        let lifecycle = Arc::new(GatewayLifecycle::new());
        if let Some(lease) = gateway_lease.clone() {
            use stravia_runtime_contract::replica_lease::{
                LeaseError, ReplicaLease, ReplicaLeaseRegistration,
            };
            lease.acquire().await.map_err(|error| {
                anyhow::anyhow!("gateway replica lease acquire failed: {error}")
            })?;
            // 续租不能被清扫、分区 DDL 或故障恢复阻塞。
            let cancellation = lifecycle.lease_cancellation.clone();
            lifecycle.spawn(async move {
                let ttl =
                    std::time::Duration::from_secs(ReplicaLeaseRegistration::DEFAULT_TTL_SECS);
                let mut interval = tokio::time::interval(ttl / 3);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let renewed = match lease.heartbeat().await {
                        Err(LeaseError::NotHeld { .. }) => lease.acquire().await,
                        result => result,
                    };
                    if let Err(error) = renewed {
                        tracing::warn!(?error, "gateway replica lease heartbeat failed");
                    }
                }
            });
        }
        history_markers.recover_public_executions().await?;
        let agent_definitions = domains.agent_definitions;
        let redaction = crate::reversible_redaction::ReversibleRedaction::new(
            Arc::clone(&storage),
            retention.clone(),
            domains.mappings,
            domains.custom_rules,
            runtime_cache.clone(),
        );
        let upload_grants = persistence.upload_grants().await?;
        let artifact_store = domains.artifact_store;
        let media_derivatives = domains.media_derivatives;
        if let Some(store) = artifact_store.as_ref() {
            let raw = storage.settings().get("artifact_settings").await?;
            let settings = crate::Gateway::parse_artifact_settings(raw.as_deref())?;
            store.configure(&settings).await?;
        }
        let compaction = domains.compaction;
        let generation_chains = generation_chain::GenerationChain::from_sql_turn_chain(
            Arc::clone(&sql_turn_chains),
            artifact_store.clone(),
            runtime_cache.clone(),
            retention.clone(),
        )
        .with_history_markers(Arc::clone(&history_markers))
        .with_redaction_references()
        .with_prompt_admissions(storage.prompt_admissions())
        .with_atomic_state(storage.vendor_plugins().clone())
        .with_compaction(compaction.clone());
        generation_chains.rebuild_prefixes().await?;
        let observation = interaction_observation::InteractionObservation::new(
            persistence.history_sqlite().cloned(),
            persistence.postgres_pool().cloned(),
            paths.diagnostics(),
            retention.clone(),
            !matches!(storage_kind, RuntimeStorageKind::Memory),
            generation_chains.clone(),
        )
        .await;
        if !matches!(storage_kind, RuntimeStorageKind::Memory) {
            crate::flight_recorder::install_panic_hook(
                paths
                    .diagnostics()
                    .join("observation-debug")
                    .join("crashes"),
            );
        }
        let admin_runtime: Arc<dyn crate::admin_seam::AdminRuntimeSeam> =
            admin_runtime.unwrap_or_else(|| Arc::new(crate::admin_seam::NoopAdminRuntimeSeam));
        let official_include_prerelease = admin_runtime
            .init_before_marketplace(crate::admin_seam::AdminInitContext {
                storage: &storage,
                storage_kind,
                sqlite_pool: persistence.sqlite_pool(),
                postgres_pool: persistence.postgres_pool(),
                runtime_cache: &runtime_cache,
                config: &config,
            })
            .await?;
        let vendor_plugins = crate::plugin::manager::VendorPlugins::open(
            storage.vendor_plugins().clone(),
            paths.plugins(),
            Some(crate::plugin::CompileCache {
                wasmtime: paths.wasmtime_cache(),
                admissions: paths.plugin_admissions(),
            }),
            Arc::clone(&vendor_shapes),
        )
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        let marketplace_client = if let Some(origin) = &config.test_plugin_marketplace_url {
            crate::plugin::marketplace::client::MarketClient::with_test_origins(
                Arc::clone(&storage),
                origin.clone(),
                origin.clone(),
                origin.clone(),
            )
            .map_err(|error| anyhow::anyhow!("invalid marketplace test origin: {error:?}"))?
        } else {
            crate::plugin::marketplace::client::MarketClient::new(
                Arc::clone(&storage),
                config.update_source_url.clone(),
                config.system_proxy_source,
            )
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let marketplace_client = crate::plugin::marketplace::client::MarketClient::new(
            Arc::clone(&storage),
            config.update_source_url.clone(),
            config.system_proxy_source,
        );
        let marketplace = Arc::new(crate::plugin::marketplace::PluginMarketplace::new(
            Arc::new(storage.vendor_plugins().clone()),
            marketplace_client,
        ));
        if let Err(error) = marketplace
            .initialize_official(official_include_prerelease)
            .await
        {
            tracing::warn!(error = ?error, "plugin marketplace official source initialization failed");
        }
        let catalog_base_url = config.catalog_base_url.clone();
        let custom_currency = storage.money().custom_currency().await?;
        let ephemeral_transfer_root = paths.artifacts().join("worker-ephemeral");
        let ephemeral_transfer_store =
            stravia_worker::EphemeralTransferStore::new(&ephemeral_transfer_root);
        let orphan_ephemeral_cleaner: Arc<
            ArcSwap<Arc<dyn stravia_worker::OrphanEphemeralFileCleaner>>,
        > = Arc::new(ArcSwap::from_pointee(Arc::new(
            stravia_worker::LocalEphemeralTransferCleaner::new(ephemeral_transfer_root),
        )));
        let worker_entitlement_provider: Arc<
            ArcSwap<Arc<dyn stravia_worker::WorkerEntitlementProvider>>,
        > = Arc::new(ArcSwap::from_pointee(Arc::new(
            stravia_worker::CeWorkerEntitlementProvider,
        )));
        let worker_admission_policy: Arc<ArcSwap<Arc<dyn stravia_worker::WorkerAdmissionPolicy>>> =
            Arc::new(ArcSwap::from_pointee(Arc::new(
                stravia_worker::CeSingleWorkerAdmissionPolicy,
            )));
        let worker_extension_registry = Arc::new(parking_lot::RwLock::new(
            stravia_worker::WorkerExtensionRegistry::default(),
        ));
        let worker_stream_broker =
            stravia_worker::WorkerStreamBroker::new(Arc::clone(&worker_extension_registry));
        let worker_storage: stravia_worker::DynWorkerStorage = Arc::clone(&storage) as _;
        let worker_transfer_service = stravia_worker::WorkerTransferService::new(
            Arc::clone(&worker_storage),
            artifact_store.clone(),
            ephemeral_transfer_store.clone(),
            Arc::clone(&orphan_ephemeral_cleaner),
        );
        let sidecar_bootstrap = stravia_worker::SidecarBootstrapManager::new();
        let worker_auth = stravia_worker::WorkerAuthService::new(
            Arc::clone(&worker_storage),
            Arc::clone(&instance_id),
            sidecar_bootstrap.clone(),
        );
        let worker_control_plane: Arc<stravia_worker::WorkerControlPlane> =
            Arc::new(stravia_worker::WorkerControlPlane::new(
                Arc::clone(&worker_storage),
                Arc::clone(&instance_id),
                stravia_worker::WorkerControlSeams {
                    admission_policy: Arc::clone(&worker_admission_policy),
                    entitlement_provider: Arc::clone(&worker_entitlement_provider),
                    extension_registry: Arc::clone(&worker_extension_registry),
                },
                setup.control_config.take().unwrap_or_default(),
            ));
        let worker_engine_upstream_source =
            Arc::new(stravia_worker::GitHubAudioCppSource::with_updater_base_url(
                http_client.clone(),
                config.update_source_url.clone(),
            ));
        let worker_download_scheduler = Arc::new(stravia_worker::WorkerDownloadScheduler::new(
            worker_storage,
            Arc::clone(&worker_control_plane),
        ));
        let fingerprints = Arc::new(crate::fingerprint::Runtime::new(
            paths.fingerprint_bank_dir(),
        ));
        let route_policy_state = router::RoutePolicyState::new(runtime_cache.clone());
        let cache_affinity = route_policy_state.affinity().clone();
        let mut gw = Self {
            config,
            storage,
            storage_kind,
            client_installation_id,
            instance_window: persistence.instance_window(instance_id.clone(), window_mode),
            instance_id,
            runtime_cache: runtime_cache.clone(),
            http_client,
            vendor_transport: Arc::clone(&vendor_transport),
            vendor_shapes: Arc::clone(&vendor_shapes),
            vendor_resolver: Arc::clone(&vendor_resolver),
            marketplace,
            vendor_plugins: vendor_plugins.clone(),
            vendor_websocket_pool: Arc::new(crate::plugin::network::VendorWebSocketPool::default()),
            provider_catalog: provider_catalog.clone(),
            catalog_sync: crate::plugin::catalog_sync::VendorCatalogSync::new(
                vendor_plugins.clone(),
                provider_catalog,
                catalog_base_url,
                vendor_transport,
                vendor_resolver,
            ),
            admin_runtime: Arc::new(ArcSwap::from_pointee(Arc::clone(&admin_runtime))),
            model_cache,
            model_cache_write: Arc::new(tokio::sync::Mutex::new(())),
            cache_affinity,
            route_policy_state,
            custom_currency: Arc::new(ArcSwapOption::new(custom_currency.map(Arc::new))),
            observation,
            retention: retention.clone(),
            history_content,
            auth_sessions: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            agent_definitions,
            artifact_store,
            upload_grants,
            cli_history_cursors,
            media_run_snapshots: stravia_media::MediaRunSnapshotStore::default(),
            media_derivatives,
            media_understanding: Arc::new(tokio::sync::RwLock::new(None)),
            hook_runtime: HookRuntime::default(),
            public_tool_registry: PublicToolRegistry::default(),
            tool_catalog_provider: Default::default(),
            history_markers,
            redaction,
            turn_chains,
            generation_chains,
            compaction,
            model_turn: model_turn::unreachable_executor(),
            web_access_run_snapshots: web_access::WebAccessRunSnapshotStore::default(),
            web_provider_registry: Arc::new(stravia_web_access::WebProviderRegistry::new()),
            public_read_fetch_policy_hook: None,
            policy_resolver: Arc::new(crate::policy::AllowAllPolicyResolver),
            web_search_runner_state: Arc::new(tokio::sync::RwLock::new(None)),
            route_media_mutation: Arc::new(tokio::sync::Mutex::new(())),
            _sqlite_pool: persistence.sqlite_pool().cloned(),
            _postgres_pool: persistence.postgres_pool().cloned(),
            history_marker_execution_gate: Arc::new(tokio::sync::RwLock::new(())),
            fingerprints,
            model_routing_hold_provider: Default::default(),
            allowance_suspension_observer: Default::default(),
            lifecycle,
            gateway_lease: gateway_lease.clone(),
            resources: Arc::default(),
            provider_model_sync: Arc::new(
                super::provider_model_sync::ProviderModelSyncRuntime::default(),
            ),
            principal_admission: Arc::new(admission::PrincipalAdmission::new()),
            project_admission: Arc::new(admission::ProjectAdmission::new()),
            rpm_admission,
            project_lifecycle_hook: Arc::new(crate::project::NoopProjectLifecycleHook),
            resource_lifecycle_hook: None,
            worker_delete_guard: Arc::new(stravia_worker::NoopWorkerDeleteGuard),
            maintenance_sweep_hook: Arc::new(stravia_worker::NoopMaintenanceSweepHook),
            worker_entitlement_provider,
            worker_admission_policy,
            worker_extension_registry,
            worker_engine_upstream_source,
            orphan_ephemeral_cleaner,
            sidecar_bootstrap,
            worker_auth,
            worker_control_plane,
            worker_download_scheduler,
            worker_stream_broker,
            ephemeral_transfer_store,
            worker_transfer_service,
            lifecycle_owner: true,
        };
        crate::startup_progress::report(
            "gateway_initialize",
            "Preparing provider integrations",
            0,
            None,
        );
        gw.vendor_plugins.synchronize(&gw).await?;
        #[cfg(debug_assertions)]
        if let Some(manifest) = std::env::var_os("STRAVIA_DEV_VENDOR_MANIFEST") {
            crate::plugin::development::reconcile(&gw, std::path::Path::new(&manifest)).await?;
        } else {
            gw.vendor_plugins.reconcile_bundled(&gw).await?;
        }
        #[cfg(not(debug_assertions))]
        gw.vendor_plugins.reconcile_bundled(&gw).await?;
        if let Err(error) = gw
            .admin_runtime()
            .upgrade_installed_provider_configurations(&gw)
            .await
        {
            tracing::warn!(error = ?error, "provider configuration startup upgrade failed");
        }
        crate::startup_progress::report("gateway_initialize", "Loading provider catalog", 0, None);
        if let Err(error) = gw.catalog_sync.bootstrap().await {
            tracing::warn!(error = ?error, "provider catalog bootstrap sync failed");
        }
        gw.install_model_turn();
        crate::startup_progress::report(
            "gateway_initialize",
            "Configuring gateway extensions",
            0,
            None,
        );
        let mut ext = setup.resolve(&gw).await?;
        if let Some(resolver) = ext.policy_resolver.take() {
            gw.policy_resolver = resolver;
        }
        if ext.tool_catalog_provider.is_some() || !ext.tool_catalog_contributors.is_empty() {
            gw.tool_catalog_provider = Arc::new(crate::public_tools::ContributedCatalog::new(
                ext.tool_catalog_provider,
                ext.tool_catalog_contributors,
            ));
        }
        if let Some(provider) = ext.window_policy_provider.take() {
            gw.instance_window.install_policy_provider(provider)?;
        }
        if let Some(sink) = ext.attempt_usage_sink.take() {
            gw.observation.install_attempt_usage_sink(sink)?;
        }
        if let Some(hook) = ext.before_key_deleted_hook.take() {
            persistence.install_before_key_deleted(hook)?;
        }
        if let Some(source) = ext.model_routing_hold_provider {
            gw.model_routing_hold_provider.get_or_init(|| source);
        }
        if let Some(observer) = ext.allowance_suspension_observer {
            gw.allowance_suspension_observer.get_or_init(|| observer);
        }
        gw.refresh_model_routing_holds();
        let runtime = gw.fingerprints.clone();
        gw.lifecycle.spawn(async move {
            if let Err(error) = runtime.banks.open().await {
                tracing::warn!(%error,"fingerprint bank unavailable");
            }
        });
        gw.project_lifecycle_hook = Arc::new(extensions::Fanout(ext.project_lifecycle_hooks));
        if !ext.resource_lifecycle_hooks.is_empty() {
            gw.resource_lifecycle_hook =
                Some(Arc::new(extensions::Fanout(ext.resource_lifecycle_hooks)));
        }
        gw.worker_delete_guard = Arc::new(extensions::Fanout(ext.worker_delete_guards));
        gw.maintenance_sweep_hook = Arc::new(extensions::Fanout(ext.maintenance_sweep_hooks));
        if let Some(provider) = ext.worker_entitlement_provider.take() {
            gw.worker_entitlement_provider.store(Arc::new(provider));
        }
        if let Some(policy) = ext.worker_admission_policy.take() {
            gw.worker_admission_policy.store(Arc::new(policy));
        }
        if !ext.worker_extension_handlers.is_empty() {
            *gw.worker_extension_registry.write() =
                stravia_worker::WorkerExtensionRegistry::new(ext.worker_extension_handlers)?;
        }
        if let Some(source) = ext.worker_engine_upstream_source.take() {
            gw.worker_engine_upstream_source = source;
        }
        if !ext.web_provider_factories.is_empty() {
            let mut registry = stravia_web_access::WebProviderRegistry::new();
            for factory in std::mem::take(&mut ext.web_provider_factories) {
                registry.register(factory).map_err(anyhow::Error::msg)?;
            }
            gw.web_provider_registry = Arc::new(registry);
        }
        gw.public_read_fetch_policy_hook = ext.public_read_fetch_policy_hook;
        {
            let scheduler = Arc::clone(&gw.worker_download_scheduler);
            let cancel = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                scheduler.run_event_loop(cancel).await;
            });
        }
        // 内置工具和搜索服务会把 Gateway 克隆存回共享状态。装配时只让它们
        // 捕获非 owner，避免最后一个宿主 Drop 后仍有内部 owner 阻止生命周期取消。
        // 保留原 owner 到装配成功，以便出错或中途取消时仍能清理已启动的任务。
        let mut internal = gw.background_clone();
        configure_gateway_extensions(
            &mut internal,
            ext.hooks,
            ext.platform_tools,
            ext.dynamic_tool_loaders,
            ext.public_tools,
            ext.agent_definitions,
        )
        .await?;
        gw = internal.clone_with_owner(true);
        drop(internal);
        // 两类周期任务共用起点，避免各自首次轮询的延迟改变错峰相位。
        let maintenance_started_at = tokio::time::Instant::now();
        gw.start_provider_model_sync(maintenance_started_at).await?;
        if gw.config.catalog_background_refresh {
            let catalog_sync = gw.catalog_sync.clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let initial_refresh = tokio::select! {
                    _ = cancellation.cancelled() => return,
                    result = catalog_sync.refresh() => result,
                };
                if let Err(error) = initial_refresh {
                    tracing::warn!(error = ?error, "provider catalog startup refresh failed");
                }

                let mut interval = tokio::time::interval(provider_catalog::REFRESH_INTERVAL);
                tokio::select! {
                    _ = cancellation.cancelled() => return,
                    _ = interval.tick() => {}
                }
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let refresh = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = catalog_sync.refresh() => result,
                    };
                    if let Err(error) = refresh {
                        tracing::warn!(error = ?error, "provider catalog refresh failed");
                    }
                }
            });
        }

        {
            let gw_sync = gw.background_clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                // 启动阶段已完成首次 synchronize，跳过 tokio::time::interval 的 t=0 立即触发，
                // 避免实例刚就绪就与紧随其后的插件变更或测试产生竞态。
                let mut interval = tokio::time::interval(Duration::from_secs(30));
                tokio::select! {
                    _ = cancellation.cancelled() => return,
                    _ = interval.tick() => {}
                }
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let synchronized = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = gw_sync.vendor_plugins.synchronize(&gw_sync) => result,
                    };
                    if let Err(error) = synchronized {
                        tracing::warn!(%error, "vendor plugin runtime synchronization failed");
                    }
                }
            });
        }

        if gw.config.marketplace_background_refresh {
            let gw_refresh = gw.background_clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let mut interval = tokio::time::interval(BACKGROUND_MARKETPLACE_REFRESH_INTERVAL);
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let refresh = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = gw_refresh.marketplace.refresh_due(&gw_refresh) => result,
                    };
                    if let Err(error) = refresh {
                        tracing::warn!(error = ?error, "plugin marketplace refresh failed");
                    }
                }
            });
        }

        gw.admin_runtime()
            .start_background_tasks(&gw, maintenance_started_at)
            .await?;

        let mut watch = EpochWatch {
            events: None,
            healthy: local_pg_epoch.is_none(),
        };
        let updates = match persistence.db() {
            Some(pool) if persistence.pg18_availability => {
                Some(gw.connect_pg18_updates(pool, &mut watch).await?)
            }
            _ => None,
        };
        let poll_interval = gw.config.config_poll_interval;
        if updates.is_some() || !poll_interval.is_zero() {
            let gw_poll = gw.background_clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            let guard = updates
                .as_ref()
                .map(|(_, projection)| projection.stop_on_drop());
            gw.lifecycle.spawn(async move {
                let _guard = guard;
                let poll = async {
                    let initial_epoch = if let Some(epoch) = local_pg_epoch {
                        Ok(epoch)
                    } else {
                        gw_poll
                            .storage
                            .settings()
                            .get(crate::storage::CONFIG_EPOCH_KEY)
                            .await
                    };
                    let mut known_epoch: i64 = initial_epoch
                        .ok()
                        .flatten()
                        .as_deref()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);

                    let hub = updates.as_ref().map(|(hub, _)| hub.as_ref());
                    let mut reconcile_now = hub.is_some();
                    loop {
                        if !reconcile_now {
                            watch.next(poll_interval, hub).await;
                        }
                        reconcile_now = false;
                        let current_result = gw_poll
                            .storage
                            .settings()
                            .get(crate::storage::CONFIG_EPOCH_KEY)
                            .await;
                        let current: i64 = match current_result {
                            Ok(val) => val.as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
                            Err(error) => {
                                tracing::warn!("config epoch poll failed: {error}");
                                continue;
                            }
                        };

                        if current > known_epoch {
                            // Provider Model prices change inside the same epoch
                            // bump: drop the shared pricing cache as soon as a new
                            // epoch is seen, so a failed route reload cannot leave
                            // stale prices behind.
                            gw_poll.route_policy_state.clear_pricing();
                            let reload = gw_poll.reload_config_epoch().await;
                            if let Err(error) = reload {
                                tracing::warn!("config epoch reload failed: {error}");
                            } else {
                                known_epoch = current;
                                tracing::debug!("model_cache reloaded (epoch={current})");
                            }
                        }
                    }
                };
                tokio::select! {
                    _ = cancellation.cancelled() => (),
                    _ = poll, if !poll_interval.is_zero() => (),
                }
                if let Some((hub, projection)) = updates {
                    if let Err(error) = projection.shutdown().await {
                        tracing::warn!(%error, "routing availability shutdown failed");
                    }
                    close_notify_hub(hub).await;
                }
            });
        }

        {
            let gw_short_sweep = gw.background_clone();
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let mut interval = tokio::time::interval(WORKER_SHORT_LIVED_SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    let now = chrono::Utc::now().timestamp_millis();
                    let sweep = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = gw_short_sweep.run_short_lived_worker_sweep_at(now) => result,
                    };
                    if let Err(error) = sweep {
                        tracing::warn!(error = ?error, "short-lived worker ttl sweep failed");
                    }
                }
            });
        }

        if gateway_lease.is_some() {
            use stravia_runtime_contract::replica_lease::ReplicaLeaseRegistration;
            let observation = gw.observation.clone();
            let markers = Arc::clone(&gw.history_markers);
            let cancellation = gw.lifecycle.cancellation.clone();
            gw.lifecycle.spawn(async move {
                let ttl =
                    std::time::Duration::from_secs(ReplicaLeaseRegistration::DEFAULT_TTL_SECS);
                let mut interval = tokio::time::interval(ttl / 2);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    observation.recover_expired_replicas().await;
                    if let Err(error) = markers.recover_public_executions().await {
                        tracing::warn!(?error, "public execution recovery failed");
                    }
                }
            });
        }

        {
            let maintenance = gw.history_maintenance();
            let artifact_store = gw.artifact_store.clone();
            let gw_retention_sweep = gw.background_clone();
            let partitions = gateway_lease.clone().zip(persistence.db().cloned());
            let cancellation = gw.lifecycle.cancellation.clone();
            let (sweep_sender, sweep_receiver) = tokio::sync::mpsc::channel(1);
            gw.lifecycle.spawn(
                gw.observation
                    .search_index_task(sweep_receiver, cancellation.clone()),
            );
            // 首轮日表维护释放咨询锁后再启动月表任务，避免两个立即 tick 互斥。
            let mut start_monthly = partitions.clone().map(|(lease, pool)| {
                let (start, ready) = tokio::sync::oneshot::channel();
                let stop = cancellation.clone();
                gw.lifecycle.spawn(async move {
                    if ready.await.is_err() {
                        return;
                    }
                    let (shutdown, rx) = tokio::sync::watch::channel(false);
                    let maintainer = pool.partition_maintainer();
                    let runner = maintainer.run_until_shutdown(
                        std::sync::Arc::new(lease),
                        stravia_observation::pg18::retention::monthly_and_gin(),
                        rx,
                    );
                    tokio::pin!(runner);
                    tokio::select! {
                        _ = &mut runner => {},
                        _ = stop.cancelled() => {
                            shutdown.send_replace(true);
                            runner.await;
                        }
                    }
                });
                start
            });
            gw.lifecycle.spawn(async move {
                let mut interval = tokio::time::interval(STORE_SWEEP_INTERVAL);
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = interval.tick() => {}
                    }

                    let now = chrono::Utc::now();
                    if let Some((lease, pool)) = &partitions {
                        let days = std::num::NonZeroU32::new(maintenance.retention.days())
                            .unwrap_or(std::num::NonZeroU32::MIN);
                        let result = tokio::select! {
                            _ = cancellation.cancelled() => return,
                            result = maintenance.observation.maintain_partitions(pool, lease, now, days) => result,
                        };
                        if let Err(error) = result {
                            tracing::warn!(?error, "observation partition maintenance failed; falling back to row sweep");
                        }
                    }
                    let now = now.timestamp_millis();
                    let sweep = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = maintenance.sweep_history(now) => result,
                    };
                    if let Err(error) = sweep {
                        tracing::warn!(error = ?error, "history retention sweep failed");
                    }
                    if let Some(start) = start_monthly.take() {
                        let _ = start.send(());
                    }
                    // 满队列表示已有对账通知，合并即可，不能阻塞回收或关闭。
                    match sweep_sender.try_send(()) {
                        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {
                            if !cancellation.is_cancelled() {
                                tracing::warn!("history search indexing task stopped");
                            }
                        }
                    }

                    if let Some(artifact_store) = artifact_store.as_ref() {
                        let artifact_result = tokio::select! {
                            _ = cancellation.cancelled() => return,
                            result = artifact_store.sweep_expired() => result,
                        };
                        if let Err(error) = artifact_result {
                            tracing::warn!(error = ?error, "artifact ttl cleanup failed");
                        }
                    }

                    let worker_retention = tokio::select! {
                        _ = cancellation.cancelled() => return,
                        result = gw_retention_sweep.run_retention_worker_sweep_at(now) => result,
                    };
                    if let Err(error) = worker_retention {
                        tracing::warn!(error = ?error, "worker retention sweep failed");
                    }
                }
            });
        }

        gw.lifecycle.spawn(Arc::clone(&gw.resources).run(
            gw.config.data_dir.clone(),
            gw.lifecycle.cancellation.clone(),
        ));
        Ok(gw)
    }

    /// 返回本实例所选窗口的内存快照，不访问磁盘；首次采样完成前返回 `None`。
    pub fn runtime_resources(
        &self,
        range: crate::runtime_resources::ResourceRange,
    ) -> Option<crate::runtime_resources::ResourceSnapshot> {
        self.resources.snapshot(range)
    }

    pub fn retention(&self) -> &crate::history_retention::HistoryRetention {
        &self.retention
    }

    pub fn history_maintenance(&self) -> crate::history_retention::HistoryMaintenance {
        crate::history_retention::HistoryMaintenance {
            retention: self.retention.clone(),
            observation: self.observation.clone(),
            turn_chain: Arc::clone(&self.turn_chains),
            resource_lifecycle_hook: self.resource_lifecycle_hook.clone(),
            prompt_admissions: self.storage.prompt_admissions(),
            atomic_state: self.storage.vendor_plugins().clone(),
            history_markers: Arc::clone(&self.history_markers),
            mappings: Arc::clone(&self.redaction.mappings),
            compaction: self.compaction.clone(),
            content: self.history_content.clone(),
        }
    }

    /// 设置保存后立即执行一轮扫描，让调小 N 立即生效。
    pub async fn sweep_history(&self) -> anyhow::Result<u64> {
        self.history_maintenance()
            .sweep_history(chrono::Utc::now().timestamp_millis())
            .await
    }

    /// Replace the in-memory currency snapshot after the management write has
    /// committed. Pricing snapshots already captured by in-flight attempts are
    /// not rewritten.
    pub fn apply_custom_currency(&self, currency: Option<crate::pricing::CustomCurrency>) {
        self.custom_currency.store(currency.map(Arc::new));
    }

    pub fn custom_currency_snapshot(&self) -> Option<Arc<crate::pricing::CustomCurrency>> {
        self.custom_currency.load_full()
    }

    /// Root API Key spend admission. Reads one cumulative row and never writes.
    /// A configured limit fails closed when the row cannot be read; an
    /// unlimited Key skips the read entirely.
    pub(crate) async fn check_api_key_spend_limit(
        &self,
        api_key_id: &str,
        spend_limit_nanos: Option<i64>,
    ) -> Result<(), crate::error::GatewayError> {
        let Some(limit) = spend_limit_nanos else {
            return Ok(());
        };
        let spend = self
            .storage
            .money()
            .api_key_spend(api_key_id)
            .await
            .map_err(|error| {
                tracing::warn!(
                    api_key_id,
                    %error,
                    "API key spend could not be read; rejecting the root request"
                );
                crate::error::GatewayError::internal(anyhow::anyhow!(
                    "API key spend could not be read"
                ))
            })?;
        let spent = crate::pricing::display_nanos(
            spend.spent_custom_nanos,
            spend.spent_usd_unconverted_nanos,
            self.custom_currency_snapshot().as_deref(),
        )
        .ok_or_else(|| {
            tracing::warn!(
                api_key_id,
                "API key spend display amount overflowed; rejecting the root request"
            );
            crate::error::GatewayError::internal(anyhow::anyhow!(
                "API key spend could not be represented"
            ))
        })?;
        if spent >= limit {
            return Err(crate::error::GatewayError::ApiKeySpendLimitReached);
        }
        Ok(())
    }

    /// Project spend admission. Reads one cumulative row and never writes.
    /// A configured limit fails closed when the row cannot be read; an
    /// unlimited Project skips the read entirely.
    pub(crate) async fn check_project_spend_limit(
        &self,
        project_id: &str,
        spend_limit_nanos: Option<i64>,
    ) -> Result<(), crate::error::GatewayError> {
        let Some(limit) = spend_limit_nanos else {
            return Ok(());
        };
        let spend = self
            .storage
            .money()
            .project_spend(project_id)
            .await
            .map_err(|error| {
                tracing::warn!(
                    project_id,
                    %error,
                    "Project spend could not be read; rejecting the root request"
                );
                crate::error::GatewayError::internal(anyhow::anyhow!(
                    "Project spend could not be read"
                ))
            })?;
        let spent = crate::pricing::display_nanos(
            spend.spent_custom_nanos,
            spend.spent_usd_unconverted_nanos,
            self.custom_currency_snapshot().as_deref(),
        )
        .ok_or_else(|| {
            tracing::warn!(
                project_id,
                "Project spend display amount overflowed; rejecting the root request"
            );
            crate::error::GatewayError::internal(anyhow::anyhow!(
                "Project spend could not be represented"
            ))
        })?;
        if spent >= limit {
            return Err(crate::error::GatewayError::ProjectSpendLimitReached);
        }
        Ok(())
    }

    /// 根请求只检查已入账的消费，不预留余额。共享密钥不读用户额度。
    pub(crate) async fn check_spend_limits(
        &self,
        owner_user_id: Option<&str>,
        project_id: &str,
        project_spend_limit_nanos: Option<i64>,
        api_key_id: &str,
        api_key_spend_limit_nanos: Option<i64>,
    ) -> Result<(), crate::error::GatewayError> {
        self.check_project_spend_limit(project_id, project_spend_limit_nanos)
            .await?;
        self.check_api_key_spend_limit(api_key_id, api_key_spend_limit_nanos)
            .await?;
        if let Some(id) = owner_user_id {
            self.check_user_spend_limit(id).await?;
        }
        Ok(())
    }

    /// 检查用户当前周期；额度和累计同一快照读取，存储失败或金额溢出时拒绝准入。
    pub(crate) async fn check_user_spend_limit(
        &self,
        id: &str,
    ) -> Result<(), crate::error::GatewayError> {
        use crate::error::GatewayError;
        let row = self.storage.money().user_spend(id).await.map_err(|error| {
            tracing::warn!(%error, "User spend could not be read; rejecting the root request");
            GatewayError::internal(anyhow::anyhow!("User spend could not be read"))
        })?;
        if let Some(limit) = row.spend_limit_nanos {
            let spent = crate::pricing::display_nanos(
                row.spend.spent_custom_nanos,
                row.spend.spent_usd_unconverted_nanos,
                self.custom_currency_snapshot().as_deref(),
            )
            .ok_or_else(|| {
                GatewayError::internal(anyhow::anyhow!("User spend could not be represented"))
            })?;
            if spent >= limit {
                return Err(GatewayError::UserSpendLimitReached);
            }
        }
        Ok(())
    }

    async fn reload_config_epoch(&self) -> anyhow::Result<()> {
        let _reload = crate::rpm::CONFIG_WRITE.lock().await;
        let value = self
            .storage
            .settings()
            .get(crate::rpm::SETTINGS_KEY)
            .await?;
        let config = crate::rpm::RpmConfig::from_setting(value.as_deref())?;
        let custom_currency = self.storage.money().custom_currency().await?;
        self.apply_custom_currency(custom_currency);
        let _ = self.load_retention_window().await?;
        self.reload_model_cache().await?;
        self.rpm_admission.configure(config);
        if let Some(keys) = self.storage.api_keys() {
            let listed = keys.list().await?;
            let mut active_ids = std::collections::HashSet::with_capacity(listed.len());
            for key in listed {
                self.principal_admission.set_limit(&key.id, key.rpm_limit);
                active_ids.insert(key.id);
            }
            self.principal_admission.retain_principals(&active_ids);
        }
        if let Some(projects) = self.storage.projects() {
            let listed = projects.list().await?;
            let mut active_ids = std::collections::HashSet::with_capacity(listed.len());
            for project in listed {
                self.project_admission
                    .set_limit(&project.id, project.rpm_limit);
                active_ids.insert(project.id);
            }
            self.project_admission.retain_projects(&active_ids);
        }
        for kind in [
            stravia_media::MediaKind::Image,
            stravia_media::MediaKind::Audio,
        ] {
            self.media_snapshot(kind, false).await?;
        }
        Ok(())
    }

    /// 根请求只准入一次，同时检查项目、密钥以及适用的个人上限。
    pub(crate) fn acquire_root_rpm(
        &self,
        owner_user_id: Option<&str>,
        user_rpm_limit: Option<i32>,
        project_id: &str,
        project_rpm_limit: Option<i32>,
        principal: &stravia_runtime_contract::Principal,
        api_key_rpm_limit: Option<i32>,
    ) -> Result<(), crate::error::GatewayError> {
        self.principal_admission.acquire_with_project(
            &self.project_admission,
            project_id,
            project_rpm_limit,
            principal,
            api_key_rpm_limit,
            owner_user_id
                .zip(user_rpm_limit)
                .map(|(id, limit)| admission::UserRpm { id, limit }),
        )
    }

    /// Registered external Web Provider factories injected via [`GatewayBuilder::web_provider_factory`].
    pub fn web_provider_registry(&self) -> &stravia_web_access::WebProviderRegistry {
        self.web_provider_registry.as_ref()
    }

    /// ADR-0073 收口：把一条上游凭据拒绝证据按条件写落库。代际已变（凭据
    /// 已被新证据替换）时不写；存储失败只记 warn，不改变原请求结果。
    pub async fn mark_provider_credential_invalid(
        &self,
        provider_id: &str,
        expected: crate::db::models::ProviderCredentialVersion,
    ) -> bool {
        match self
            .storage
            .providers()
            .mark_credential_invalid(provider_id, expected)
            .await
        {
            Ok(true) => {
                tracing::warn!(
                    provider_id,
                    "provider credentials marked invalid after upstream authentication rejection"
                );
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(provider_id, %error, "failed to record provider credential invalidation");
                false
            }
        }
    }

    /// ADR-0073 收口：新凭据证据出现时清除失效标记（OAuth 刷新成功等不改
    /// Provider 行的路径）；写失败同样只记 warn。
    pub async fn clear_provider_credential_invalid(&self, provider_id: &str) {
        if let Err(error) = self
            .storage
            .providers()
            .clear_credential_invalid(provider_id)
            .await
        {
            tracing::warn!(provider_id, %error, "failed to clear provider credential invalidation");
        }
    }

    /// ADR-0111 收口：将一条确定性的上游账号受限/需验证证据按代际条件写落库，
    /// 宿主侧再次校验 URL 安全性；写失败只记 warn，不改变原请求结果。
    pub async fn record_provider_account_hold(
        &self,
        provider_id: &str,
        mut evidence: crate::db::models::ProviderAccountHoldEvidence,
    ) -> bool {
        evidence.action_url = evidence
            .action_url
            .as_deref()
            .and_then(crate::admin_seam::validate_account_hold_url);
        evidence.learn_more_url = evidence
            .learn_more_url
            .as_deref()
            .and_then(crate::admin_seam::validate_account_hold_url);
        evidence.account_label = evidence
            .account_label
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        match self
            .storage
            .providers()
            .record_account_hold(provider_id, &evidence)
            .await
        {
            Ok(true) => {
                tracing::warn!(
                    provider_id,
                    reason = evidence.reason.as_str(),
                    source_operation = %evidence.source_operation,
                    has_action_url = evidence.action_url.is_some(),
                    "provider placed on account hold pending manual intervention"
                );
                self.admin_runtime().notify_allowance_changed();
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(provider_id, %error, "failed to record provider account hold");
                false
            }
        }
    }

    /// ADR-0111 收口：清除账号挂起并推进 `cleared_at_micros` 水位。
    pub async fn clear_provider_account_hold(&self, provider_id: &str) -> anyhow::Result<bool> {
        let cleared_at_micros = chrono::Utc::now().timestamp_micros();
        let was_held = self
            .storage
            .providers()
            .clear_account_hold(provider_id, cleared_at_micros)
            .await?;
        if was_held {
            tracing::info!(provider_id, "provider account hold cleared");
        }
        self.admin_runtime().notify_allowance_changed();
        Ok(was_held)
    }

    pub fn web_access(&self) -> web_access::WebAccessService {
        web_access::WebAccessService::new(self.clone())
    }

    pub async fn web_search_runner(&self) -> anyhow::Result<stravia_web_search::WebSearchRunner> {
        self.web_search_runner_state
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Web Search Runner is unavailable"))
    }

    pub fn hook_runtime(&self) -> &HookRuntime {
        &self.hook_runtime
    }

    pub fn agent_definitions(&self) -> &agent::AgentDefinitionRegistry {
        &self.agent_definitions
    }

    pub fn artifact_store(
        &self,
    ) -> Option<&Arc<dyn stravia_runtime_contract::artifact::ArtifactStore>> {
        self.artifact_store.as_ref()
    }

    pub async fn vendor_proxy_snapshot(
        &self,
        proxy_mode: &str,
    ) -> anyhow::Result<crate::outbound_proxy::ResolvedOutboundProxy> {
        let selection = crate::outbound_proxy::ProxySelection::parse(proxy_mode)?;
        crate::outbound_proxy::ResolvedOutboundProxy::resolve_from_store(
            &selection,
            self.storage.settings(),
            self.config.system_proxy_source,
        )
        .await
    }
}

fn pg_config(config: &SqlStorageConfig) -> anyhow::Result<stravia_db::PgPoolConfig> {
    let mut pg = stravia_db::PgPoolConfig::server(
        config
            .configured_url()
            .context("postgres storage url is empty")?,
    );
    pg.direct_url.clone_from(&config.direct_url);
    pg.max_connections = config.max_connections;
    pg.min_connections = config.min_connections;
    if let Some(timeout) = config.idle_timeout {
        pg.idle_timeout_secs = timeout.as_secs();
    }
    Ok(pg)
}

async fn connect_pg_target(config: &SqlStorageConfig) -> anyhow::Result<stravia_db::DbPool> {
    let db = stravia_db::DbPool::connect(pg_config(config)?).await?;
    let direct = db.has_dedicated_direct_pool().then(|| db.direct());
    for pool in std::iter::once(db.primary()).chain(direct) {
        if let Err(error) = check_pg_target(&sqlx::PgPool::from_native(pool.clone())).await {
            db.close().await;
            return Err(error);
        }
    }
    Ok(db)
}

async fn check_pg_target(pool: &Pool<Postgres>) -> anyhow::Result<()> {
    let (version, legacy): (i32, bool) = sqlx::query_as(
        "SELECT current_setting('server_version_num')::int,
         to_regclass('_stravia_migrations') IS NULL AND
         (to_regclass('_sqlx_migrations') IS NOT NULL OR to_regclass('providers') IS NOT NULL)",
    )
    .fetch_one(pool)
    .await?;
    validate_pg_target(version, legacy)
}

fn validate_pg_target(version: i32, legacy: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        version >= 180000,
        "请先将外部 PostgreSQL 升级至 18 或更高版本后重启服务。当前 server_version_num={version}"
    );
    anyhow::ensure!(
        !legacy,
        "检测到 PostgreSQL v1 旧库。请先备份原库，使用 stravia-v1-to-v2 一次性迁移到全新的 PostgreSQL 18+ 空库，然后切换连接并重启。"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn epoch_watch_tracks_disconnect_lag_reconnect_and_close() {
        use tokio::time::Instant;
        let (sender, events) = tokio::sync::broadcast::channel(1);
        let mut watch = EpochWatch {
            events: Some(events),
            healthy: false,
        };
        let normal = Duration::from_secs(3);
        let fast = Duration::from_millis(200);
        for (signal, expected) in [
            (None, fast), // QueuedForReconnect
            (Some(PgNotifySignal::Reconnected), normal),
            (Some(PgNotifySignal::Disconnected), fast),
            (Some(PgNotifySignal::Reconnected), normal),
        ] {
            if let Some(signal) = signal {
                sender.send(signal).unwrap();
                let before = Instant::now();
                watch.next(normal, None).await;
                assert_eq!(before.elapsed(), Duration::ZERO);
            }
            let before = Instant::now();
            watch.next(normal, None).await;
            assert_eq!(before.elapsed(), expected);
        }
        sender.send(PgNotifySignal::Disconnected).unwrap();
        sender.send(PgNotifySignal::Reconnected).unwrap();
        let before = Instant::now();
        watch.next(normal, None).await;
        assert!(!watch.healthy);
        watch.next(normal, None).await;
        assert!(watch.healthy);
        drop(sender);
        watch.next(normal, None).await;
        assert!(watch.events.is_none());
        assert_eq!(before.elapsed(), Duration::ZERO);
        watch.next(normal, None).await;
        assert_eq!(before.elapsed(), fast);
    }

    #[test]
    fn pg_target_requires_18_and_clean_migration() {
        assert!(
            validate_pg_target(160016, true)
                .unwrap_err()
                .to_string()
                .contains("升级至 18")
        );
        assert!(
            validate_pg_target(180007, true)
                .unwrap_err()
                .to_string()
                .contains("stravia-v1-to-v2")
        );
        validate_pg_target(180000, false).unwrap();
    }

    #[tokio::test]
    async fn postgres_external_cache_is_optional() -> anyhow::Result<()> {
        let mut config = GatewayConfig::default();
        config.storage.backend = StorageBackendKind::Postgres;
        Gateway::check_runtime_cache(&config).await?;
        config.cache.redis_url = Some("  ".into());
        Gateway::check_runtime_cache(&config).await?;
        config.cache.redis_url = Some("invalid-scheme://localhost".into());
        Gateway::check_runtime_cache(&config)
            .await
            .expect_err("configured cache must be validated");
        config.storage.backend = StorageBackendKind::Sqlite;
        Gateway::check_runtime_cache(&config).await
    }

    #[tokio::test]
    async fn pg18_key_delete_hook_runs_under_lock_and_rolls_back() -> anyhow::Result<()> {
        use stravia_runtime_contract::{db::DbValue, usage::HookError};

        struct Probe;
        #[async_trait::async_trait]
        impl GatewayExtension for Probe {
            async fn install(
                &self,
                _: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<()> {
                ext.before_key_deleted_hook = Some(Arc::new(Probe));
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl crate::BeforeKeyDeletedHook for Probe {
            async fn before_key_deleted(
                &self,
                tx: &mut dyn crate::ExtensionTx,
                id: &str,
            ) -> Result<(), HookError> {
                // 此单写者夹具中，FOR UPDATE 将当前事务 ID 写入父行 xmax。
                let rows = tx.execute(
                    "DELETE FROM test_sessions s USING api_keys k WHERE s.key_id=k.id AND k.id=$1
                     AND k.xmax=pg_current_xact_id()::xid",
                    &[DbValue::text(id)],
                ).await?;
                assert_eq!(rows, 1);
                Err(HookError::Unavailable("gc offline".into()))
            }
        }

        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[
            "CREATE TABLE test_sessions(key_id text REFERENCES api_keys(id) ON DELETE CASCADE)",
        ])
        .await?;
        let dir = tempfile::tempdir()?;
        let store = Arc::new(Pg18DomainStore::new(db.pool().clone()));
        let gw = Gateway::builder(GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .storage(store.clone())
        .extension(Arc::new(Probe))
        .build()
        .await?;
        assert!(
            store
                .install_before_key_deleted(Arc::new(Probe))
                .unwrap_err()
                .to_string()
                .contains("already installed")
        );
        let keys = store.api_keys();
        let key = keys
            .create(
                None,
                serde_json::from_value(serde_json::json!({"name":"bound"}))?,
            )
            .await?;
        let pool = db.pool().primary();
        sqlx::query("INSERT INTO test_sessions VALUES ($1)")
            .bind(&key.id)
            .execute(pool)
            .await?;
        let err = keys.delete(&key.id).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<HookError>(),
            Some(HookError::Unavailable(_))
        ));
        sqlx::query("SELECT 1 FROM api_keys k JOIN test_sessions s ON s.key_id=k.id WHERE k.id=$1")
            .bind(&key.id)
            .fetch_one(pool)
            .await?;
        gw.shutdown().await;
        db.cleanup().await
    }

    #[tokio::test]
    #[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
    async fn pg18_gateway_starts_without_redis() -> anyhow::Result<()> {
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let dir = tempfile::tempdir()?;
        let mut config = GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            config_poll_interval: Duration::from_secs(3),
            ..Default::default()
        };
        config.storage.backend = StorageBackendKind::Postgres;
        config.storage.postgres.url = Some(db.database_url().to_owned());
        config.catalog_background_refresh = false;
        config.marketplace_background_refresh = false;
        config.allowance_background_refresh = false;
        let result = async {
            let gw = Gateway::prepare(config)
                .await?
                .with_pg18_availability()
                .start()
                .await?;
            assert!(gw.route_policy_state.availability_snapshot().is_some());
            let previous = gw.model_cache.load_full();
            gw.storage
                .settings()
                .set(crate::storage::CONFIG_EPOCH_KEY, "100")
                .await?;
            let refreshed = tokio::time::timeout(Duration::from_millis(500), async {
                while Arc::ptr_eq(&previous, &gw.model_cache.load_full()) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            gw.request_shutdown();
            assert!(!gw.lifecycle.lease_cancellation.is_cancelled());
            gw.shutdown().await;
            assert!(gw.lifecycle.lease_cancellation.is_cancelled());
            refreshed?;
            Ok(())
        }
        .await;
        db.cleanup().await?;
        result
    }

    #[tokio::test]
    #[ignore = "requires PG 18 and isolated STRAVIA_TEST_POSTGRES_URL"]
    async fn gateway_stops_projection_on_shutdown_and_last_owner_drop() -> anyhow::Result<()> {
        use storage::pg18::routing_availability::{AVAILABILITY_CHANNEL, RoutingAvailability};
        use stravia_db::{PgNotifyHub, PgNotifySignal};
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let pool = db.pool();
        let hub = Arc::new(pool.connect_notify_hub().await?);
        hub.listen("shutdown_barrier").await?;
        for graceful in [true, false] {
            let directory = tempfile::tempdir()?;
            let mut config = GatewayConfig {
                data_dir: directory.path().to_owned(),
                ..Default::default()
            };
            config.storage.backend = StorageBackendKind::Postgres;
            config.storage.postgres.url = Some(db.database_url().to_owned());
            let gw = Gateway::new(config).await?;
            let projection = Arc::new(RoutingAvailability::attach(pool.clone(), &hub).await?);
            gw.attach_pg18_availability(projection.clone())?;
            let policy = gw.route_policy_state.clone();
            if graceful {
                gw.shutdown().await;
            } else {
                drop(gw);
            }
            tokio::time::timeout(Duration::from_secs(2), projection.wait_stopped()).await??;
            projection.shutdown().await?;
            let mut events = hub.subscribe();
            PgNotifyHub::notify(pool.primary(), AVAILABILITY_CHANNEL, "unexpected").await?;
            PgNotifyHub::notify(pool.primary(), "shutdown_barrier", "done").await?;
            assert!(
                matches!(tokio::time::timeout(Duration::from_secs(2), events.recv()).await??,
                PgNotifySignal::Message(event) if event.channel == "shutdown_barrier")
            );
            drop(policy);
        }
        Arc::into_inner(hub)
            .context("listener released")?
            .shutdown()
            .await;
        db.cleanup().await
    }

    #[tokio::test]
    async fn builder_host_preflight_can_abort_before_core_migrations() -> anyhow::Result<()> {
        struct RejectHistory {
            empty: bool,
        }

        #[async_trait::async_trait]
        impl migrations::HostMigrations for RejectHistory {
            async fn validate_sqlite(
                &self,
                conn: &mut sqlx::SqliteConnection<'_>,
            ) -> anyhow::Result<()> {
                assert_preflight_schema(conn, self.empty).await?;
                anyhow::bail!("incompatible host history")
            }

            async fn apply_sqlite(&self, _: &sqlx::SqlitePool) -> anyhow::Result<usize> {
                panic!("failed preflight must prevent host migrations")
            }

            fn postgres_lock_key(&self) -> i64 {
                unreachable!()
            }

            async fn validate_postgres(
                &self,
                _: &mut sqlx::PgConnection<'_>,
            ) -> anyhow::Result<()> {
                unreachable!()
            }

            async fn apply_postgres(&self, _: &mut sqlx::PgConnection<'_>) -> anyhow::Result<()> {
                unreachable!()
            }
        }

        async fn assert_preflight_schema(
            conn: &mut sqlx::SqliteConnection<'_>,
            empty: bool,
        ) -> anyhow::Result<()> {
            if empty {
                let tables: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE type = 'table'")
                        .fetch_one(conn)
                        .await?;
                assert_eq!(tables, 0);
            } else {
                let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
                    .fetch_one(conn)
                    .await?;
                assert_eq!(version, 1);
            }
            Ok(())
        }

        for empty in [true, false] {
            let directory = tempfile::tempdir()?;
            let paths = crate::data_paths::DataPaths::new(directory.path());
            if !empty {
                crate::test_support::seed_sqlite_file_through(&paths.database(), 1).await?;
            }
            let error = GatewayBuilder::new(GatewayConfig {
                data_dir: directory.path().to_owned(),
                ..Default::default()
            })
            .host_migrations(Arc::new(RejectHistory { empty }))
            .build()
            .await
            .err()
            .expect("host rejection must abort startup");
            assert_eq!(error.root_cause().to_string(), "incompatible host history");
            let pool = crate::db::init_pool(directory.path()).await?;
            let mut conn = pool.acquire().await?;
            assert_preflight_schema(&mut conn, empty).await?;
            drop(conn);
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn installation_identity_survives_concurrent_initialization_and_restart()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let db_path = directory.path().join("identity.sqlite");
        crate::test_support::seed_sqlite_file_latest(&db_path).await?;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options.clone())
            .await?;
        let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool.clone()));
        let first_dir = tempfile::tempdir()?;
        let second_dir = tempfile::tempdir()?;
        let first_config = GatewayConfig {
            data_dir: first_dir.path().to_path_buf(),
            ..Default::default()
        };
        let second_config = GatewayConfig {
            data_dir: second_dir.path().to_path_buf(),
            ..Default::default()
        };
        let (first, second) = tokio::join!(
            Gateway::from_storage(first_config.clone(), Arc::clone(&storage)),
            Gateway::from_storage(second_config, Arc::clone(&storage))
        );
        let first = first?;
        let second = second?;
        assert_eq!(first.storage_kind, RuntimeStorageKind::Sqlite);
        assert!(first.sqlite_pool().is_some());
        assert!(first.artifact_store().is_some());
        assert!(first.media_derivatives.is_some());
        let identity = Arc::clone(&first.client_installation_id);
        assert_eq!(identity, second.client_installation_id);
        assert_eq!(
            uuid::Uuid::parse_str(&identity)?.to_string(),
            identity.as_ref()
        );
        first.shutdown().await;
        second.shutdown().await;
        drop(first);
        drop(second);
        drop(storage);
        pool.close().await;

        let reopened = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(options)
            .await?;
        let reopened_storage: DynStorage = Arc::new(SqliteStorage::from_pool(reopened.clone()));
        let restarted =
            Gateway::from_storage(first_config.clone(), Arc::clone(&reopened_storage)).await?;
        assert_eq!(identity, restarted.client_installation_id);
        restarted.shutdown().await;
        drop(restarted);

        let isolated_storage: DynStorage = Arc::new(crate::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
        let isolated = Gateway::from_storage(first_config.clone(), isolated_storage).await?;
        assert_ne!(identity, isolated.client_installation_id);
        assert_eq!(isolated.storage_kind, RuntimeStorageKind::Memory);
        assert!(isolated.sqlite_pool().is_none());
        assert!(isolated.artifact_store().is_none());
        assert!(isolated.media_derivatives.is_none());
        isolated.shutdown().await;
        drop(isolated);

        reopened_storage
            .settings()
            .set(CLIENT_INSTALLATION_ID_KEY, "corrupt")
            .await?;
        let error = match Gateway::from_storage(first_config, Arc::clone(&reopened_storage)).await {
            Ok(_) => panic!("corrupt identity was accepted"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("invalid client installation identity"));
        assert_eq!(
            reopened_storage
                .settings()
                .get(CLIENT_INSTALLATION_ID_KEY)
                .await?
                .as_deref(),
            Some("corrupt")
        );
        Ok(())
    }

    fn vendor_request(
        gateway: &Gateway,
        proxy: crate::outbound_proxy::ResolvedOutboundProxy,
        http1: bool,
        url: &str,
    ) -> anyhow::Result<Arc<dyn stravia_vendor_runtime::HostHttpResponse>> {
        use crate::plugin::{
            VendorOperationTracker,
            network::VendorNetwork,
            permissions::{NetworkOrigin, NetworkPolicy},
        };
        use stravia_vendor_sdk::net::{HttpVersion, Options, Request};

        let operation = VendorOperationTracker::default().begin("gateway-transport-test")?;
        let origin = url::Url::parse(url)?.origin().ascii_serialization();
        let network = VendorNetwork::new(
            Arc::clone(&gateway.vendor_transport),
            VendorNetworkConfig {
                shapes: Arc::clone(&gateway.vendor_shapes),
                resolver: Arc::clone(&gateway.vendor_resolver),
            },
            proxy,
            NetworkPolicy::compile([NetworkOrigin::Exact(origin)])?,
            operation,
            stravia_runtime_contract::CancellationToken::new(),
            "openai".into(),
        );
        let mut options = Options::new();
        options.http_version(if http1 {
            HttpVersion::Http1
        } else {
            HttpVersion::Auto
        })?;
        network
            .http_start(Request::new("GET", url), options)
            .map_err(|failure| anyhow::anyhow!(failure.message))
    }

    async fn vendor_text(
        gateway: &Gateway,
        proxy: crate::outbound_proxy::ResolvedOutboundProxy,
        http1: bool,
        url: &str,
    ) -> anyhow::Result<String> {
        let response = vendor_request(gateway, proxy, http1, url)?;
        assert_eq!(
            response
                .status()
                .await
                .map_err(|failure| anyhow::anyhow!(failure.message))?,
            200
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .read_body()
            .await
            .map_err(|failure| anyhow::anyhow!(failure.message))?
        {
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8(body)?)
    }

    #[tokio::test]
    async fn direct_and_explicit_vendor_clients_ignore_ambient_proxy() -> anyhow::Result<()> {
        const CHILD_ENV: &str = "STRAVIA_TEST_DIRECT_PROXY_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // 环境代理在子进程中固定，避免修改全局环境污染并行测试。
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let proxy_url = format!("http://{}", listener.local_addr()?);
            let app = axum::Router::new().fallback(|| async { "ambient proxy" });
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let test_name = std::thread::current()
                .name()
                .context("test thread has no name")?
                .to_owned();
            let mut command = tokio::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", &test_name, "--nocapture"])
                .env(CHILD_ENV, "1")
                .env("NO_PROXY", "")
                .env("no_proxy", "");
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                command.env(key, &proxy_url);
            }
            let output = command.output().await;
            server.abort();
            let output = output?;
            anyhow::ensure!(
                output.status.success(),
                "isolated proxy regression failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", origin_listener.local_addr()?);
        let origin_server = tokio::spawn(async move {
            axum::serve(
                origin_listener,
                axum::Router::new().fallback(|| async { "direct origin" }),
            )
            .await
        });
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let explicit = format!("http://{}", proxy_listener.local_addr()?);
        let explicit_server = tokio::spawn(async move {
            axum::serve(
                proxy_listener,
                axum::Router::new().fallback(|| async { "explicit proxy" }),
            )
            .await
        });
        let directory = tempfile::tempdir()?;
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: directory.path().to_path_buf(),
                catalog_base_url: None,
                ..Default::default()
            },
            Arc::new(crate::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )),
        )
        .await?;
        let result = async {
            use crate::outbound_proxy::{
                OutboundProxyEntry, OutboundProxySettings, ResolvedOutboundProxy,
            };
            for http1 in [false, true] {
                assert_eq!(
                    vendor_text(&gateway, ResolvedOutboundProxy::Direct, http1, &origin).await?,
                    "direct origin"
                );
                let selected = ResolvedOutboundProxy::Explicit {
                    url: explicit.clone(),
                    force_http1: http1,
                };
                assert_eq!(
                    vendor_text(&gateway, selected, http1, &origin).await?,
                    "explicit proxy"
                );
                let system = ResolvedOutboundProxy::System(crate::config::SystemProxySource::Environment);
                assert_eq!(
                    vendor_text(&gateway, system, http1, &origin).await?,
                    "ambient proxy"
                );
            }
            let admin = gateway.admin();
            let saved = serde_json::to_string(&OutboundProxySettings {
                proxies: vec![OutboundProxyEntry {
                    id: "p1".into(),
                    name: "Explicit".into(),
                    url: explicit.clone(),
                }],
            })?;
            admin.set_setting(crate::outbound_proxy::SETTINGS_KEY, &saved).await?;
            let invalid = serde_json::json!({"proxies":[{"id":"bad","name":"Bad","url":"ftp://user:secret@127.0.0.1:1"}]}).to_string();
            let error = admin.set_setting(crate::outbound_proxy::SETTINGS_KEY, &invalid).await.unwrap_err();
            assert!(!error.to_string().contains("secret"));
            assert_eq!(admin.get_setting(crate::outbound_proxy::SETTINGS_KEY).await?, Some(saved));
            assert_eq!(vendor_text(&gateway, gateway.vendor_proxy_snapshot("p1").await?, false, &origin).await?, "explicit proxy");
            assert_eq!(vendor_text(&gateway, gateway.vendor_proxy_snapshot("system").await?, false, &origin).await?, "ambient proxy");
            assert_eq!(vendor_text(&gateway, gateway.vendor_proxy_snapshot("none").await?, false, &origin).await?, "direct origin");
            assert!(gateway.vendor_proxy_snapshot("missing").await.is_err());
            anyhow::Ok(())
        }
        .await;
        gateway.shutdown().await;
        origin_server.abort();
        explicit_server.abort();
        result
    }

    #[tokio::test]
    async fn vendor_stream_continues_past_three_hundred_seconds() -> anyhow::Result<()> {
        use axum::body::Body;
        use bytes::Bytes;
        use futures::StreamExt;

        let directory = tempfile::tempdir()?;
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: directory.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(crate::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )),
        )
        .await?;
        let result = async {
            for proxied in [false, true] {
                for http1 in [false, true] {
                    let (sender, receiver) = tokio::sync::mpsc::channel::<Bytes>(1);
                    let receiver = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
                    let app = axum::Router::new().fallback(move || {
                        let receiver = Arc::clone(&receiver);
                        async move {
                            let stream = tokio_stream::wrappers::ReceiverStream::new(
                                receiver.lock().await.take().expect("one request"),
                            );
                            Body::from_stream(stream.map(Ok::<_, std::convert::Infallible>))
                        }
                    });
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                    let origin = format!("http://{}", listener.local_addr()?);
                    let server = tokio::spawn(async move { axum::serve(listener, app).await });
                    let proxy = if proxied {
                        crate::outbound_proxy::ResolvedOutboundProxy::Explicit {
                            url: origin.clone(),
                            force_http1: http1,
                        }
                    } else {
                        crate::outbound_proxy::ResolvedOutboundProxy::Direct
                    };
                    let request_url = if proxied {
                        "http://127.0.0.1:9/stream"
                    } else {
                        &origin
                    };
                    sender.send(Bytes::from_static(b"first")).await?;
                    let response = vendor_request(&gateway, proxy, http1, request_url)?;
                    assert_eq!(response.status().await.unwrap(), 200);
                    assert_eq!(response.read_body().await.unwrap().unwrap(), b"first");
                    let streamed = async {
                        for part in [b"second".as_slice(), b"third", b"after-300s"] {
                            // 只推进传输层时钟；读取真实 socket 时恢复时钟，
                            // 避免 Tokio 空闲自动跳时把网络调度误判成超时。
                            tokio::time::pause();
                            tokio::time::advance(Duration::from_secs(101)).await;
                            tokio::time::resume();
                            sender.send(Bytes::copy_from_slice(part)).await?;
                            assert_eq!(
                                response.read_body().await.unwrap().unwrap().as_slice(),
                                part
                            );
                        }
                        drop(sender);
                        assert!(response.read_body().await.unwrap().is_none());
                        anyhow::Ok(())
                    }
                    .await;
                    server.abort();
                    streamed?;
                }
            }
            anyhow::Ok(())
        }
        .await;
        gateway.shutdown().await;
        result
    }

    #[tokio::test]
    async fn gateway_runtime_damaged_audio_does_not_block_limits_or_project_override()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gw = Gateway::new(GatewayConfig {
            data_dir: dir.path().into(),
            config_poll_interval: std::time::Duration::ZERO,
            ..Default::default()
        })
        .await?;
        let project = gw
            .admin()
            .create_project(crate::db::models::CreateProject {
                name: "Audio override".into(),
                ..Default::default()
            })
            .await?;
        let key = gw
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                project_id: Some(project.id.clone()),
                name: "Local".into(),
                key: None,
                rpm_limit: None,
                expires_at: None,
                history_recall_enabled: false,
                transparent_injection_enabled: false,
                spend_reset_policy: None,
                spend_limit: None,
            })
            .await?;
        // 先用旧配额占满两个窗口。库中均不限额，刷新后应分别释放。
        let principal = stravia_runtime_contract::Principal::new(key.id.clone());
        let admit = |project_limit, key_limit| {
            gw.acquire_root_rpm(
                None,
                None,
                &project.id,
                project_limit,
                &principal,
                key_limit,
            )
        };
        admit(Some(1), Some(1))?;
        assert!(admit(None, Some(1)).is_err());
        assert!(admit(Some(1), None).is_err());
        let config = crate::rpm::RpmConfig {
            total_wait_ms: 12000,
            ..Default::default()
        };
        gw.storage
            .settings()
            .set(crate::rpm::SETTINGS_KEY, &serde_json::to_string(&config)?)
            .await?;
        gw.storage
            .settings()
            .set(
                crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY,
                "{",
            )
            .await?;
        assert!(
            gw.media_snapshot(stravia_media::MediaKind::Audio, true)
                .await
                .is_err()
        );
        gw.reload_config_epoch().await?;
        assert_eq!(gw.rpm_admission.default_worker_wait_ms(), 12000);
        admit(None, Some(1))?;
        admit(Some(1), None)?;
        let overrides = serde_json::json!({"media_understanding":{"audio":{"mode":"override","config":{"enabled":true,"model_id":"project-model","mode":"stt_bridge","default_language":"en"}}}});
        gw.storage
            .projects()
            .unwrap()
            .update_feature_overrides(&project.id, overrides)
            .await?;
        let resolver = crate::project_features::EffectiveProjectConfigResolver::new(gw.clone());
        let (definition, audio) = resolver
            .resolve_media_understanding_audio(&project.id)
            .await?;
        assert_eq!(definition.model_id.as_deref(), Some("project-model"));
        assert_eq!(audio.default_language.as_deref(), Some("en"));
        assert_eq!(
            resolver
                .resolve_all(&project.id)
                .await?
                .media_understanding_audio,
            definition
        );
        gw.shutdown().await;
        Ok(())
    }
    #[tokio::test]
    async fn storage_health_is_reachable_for_sqlite_gateway() -> anyhow::Result<()> {
        let data_dir = tempfile::tempdir()?;
        let gateway = Gateway::new(GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await?;
        let health = gateway.storage.bootstrap().health().await?;
        assert!(
            health.can_connect,
            "SQLite health check should report can_connect"
        );
        assert!(
            health.schema_compatible,
            "SQLite health check should report schema_compatible after migration"
        );
        gateway.shutdown().await;
        gateway
            ._sqlite_pool
            .as_ref()
            .expect("Gateway SQLite pool")
            .close()
            .await;
        drop(gateway);
        data_dir.close()?;
        Ok(())
    }

    #[tokio::test]
    async fn proxied_http_requests_reuse_connections_across_vendor_snapshots() -> anyhow::Result<()>
    {
        use axum::extract::{ConnectInfo, State};
        use std::collections::BTreeSet;
        use std::net::SocketAddr;

        let connections = Arc::new(tokio::sync::Mutex::new(BTreeSet::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let proxy_url = format!("http://{}", listener.local_addr()?);
        let app = axum::Router::new()
            .fallback(
                |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                 State(connections): State<
                    Arc<tokio::sync::Mutex<BTreeSet<SocketAddr>>>,
                >| async move {
                    connections.lock().await.insert(peer);
                    "proxy response"
                },
            )
            .with_state(Arc::clone(&connections));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        let directory = tempfile::tempdir()?;
        let gateway = Gateway::from_storage(
            GatewayConfig {
                data_dir: directory.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(crate::storage::MemoryStorage::new(
                Vec::new(),
                Vec::new(),
                vec![(
                    crate::outbound_proxy::SETTINGS_KEY.into(),
                    serde_json::to_string(&crate::outbound_proxy::OutboundProxySettings {
                        proxies: vec![crate::outbound_proxy::OutboundProxyEntry {
                            id: "p1".into(),
                            name: "Reuse Proxy".into(),
                            url: proxy_url,
                        }],
                    })?,
                )],
            )),
        )
        .await?;
        let result = async {
            for _ in 0..2 {
                let proxy = gateway.vendor_proxy_snapshot("p1").await?;
                let body = vendor_text(&gateway, proxy, false, "http://127.0.0.1:9/vendor").await?;
                assert_eq!(body, "proxy response");
            }
            assert_eq!(connections.lock().await.len(), 1);
            anyhow::Ok(())
        }
        .await;
        gateway.shutdown().await;
        server.abort();
        result
    }
}
