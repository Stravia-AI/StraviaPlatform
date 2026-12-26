---
status: accepted
---

# ADR-0122: 以 `stravia-db` 隔离 `sqlx` 并确立零驱动透传 SPI 与社区版领域视图

本决策延续并升级 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md) 的社区版/专业版物理双账本隔离架构，引入独立 workspace crate `backend/crates/stravia-db` 收口全部 PostgreSQL 18 驱动细节，并在 `backend/crates/stravia-runtime-contract` 确立**零 `sqlx` 透传**的跨层 SPI 与 4 个只读社区版领域视图，彻底清零专业版业务 crate 对社区版表的直接原始 SQL 访问，同时在数据库与契约层面锁定社区版↔专业版 18 条跨库外键的兼容性边界。

## 背景

在现网架构中，数据库抽象与跨仓扩展边界存在 4 处紧耦合问题：

1. **驱动类型穿透公共契约**：`HostMigrations`、`WindowPolicyTx` 与 `AttemptUsageTx` 直接在公共 trait 签名中暴露 `sqlx::PgConnection` / `sqlx::SqliteConnection` / `sqlx::Transaction`，迫使专业版全部 6 个数据库 crate 与 `stravia-sql` / `sqlx` 版本强绑定。
2. **专业版跨社区版原始 SQL 散落**：逐行审计证实专业版存在 13 处直接查询社区版 `admin_sessions`、`admin_identity`、`projects`、`api_keys`、`prompt_admissions` 的原始 SQL，一旦社区版表结构升级极易引发跨仓静默断裂。
3. **缺少统一多副本存活身份与删前事务钩子**：专业版 `ee_worker_slots`、`ee_js_executions` 与社区版崩溃恢复各自维护随机实例 ID；社区版 `DELETE FROM api_keys` 触发专业版 FK #14（`ee_js_sessions.key_id ON DELETE CASCADE`）前缺乏同事务前置钩子回收 256 MiB 外部快照。
4. **单条同步用量回调与单通道连接池瓶颈**：`AttemptUsageSink` 在每次 LLM attempt 事务内同步回调导致专业版用量表锁串行；`PostgresAdapter` 仅支持单一连接 URL，无法在前置 `PgBouncer` `transaction` 池下为 `LISTEN/NOTIFY` 与会话级咨询锁分流。

## 决策

### 1. 新建 `stravia-db` 与零驱动依赖红线

- 新建 `backend/crates/stravia-db/`（通过根 `Cargo.toml` `[workspace.dependencies]` 导出），仅依赖 `sqlx-pg`（纯 PostgreSQL，零 SQLite），收口连接池、能力探测、中性事务适配、基线引导、分区维护、`PgNotifyHub`、`PgReplicaLease`、`PgCeDomainViews` 与 `#[cfg(feature = "test-harness")]` 3 层 PG 18 测试夹具。
- **零驱动透传铁律**：`stravia-runtime-contract` 及所有对外 SPI trait 签名中严禁出现 `sqlx::*`、`tokio_postgres::*` 或 `deadpool_postgres::*`，由 `cargo tree --offline -p stravia-runtime-contract` 持续门禁守卫。
- **双通道连接配置（`DbConfig` / `PgPoolConfig`）**：正式预留可选 `direct_url` 与 `listen_url`（未配置时自动逐级回退 `database_url`），搭配 `Server`（默认 32 连接）与 `DesktopSidecar`（默认 8 连接）双档位，使服务端在前置 `PgBouncer >= 1.26.2` `transaction` 池时，将迁移/维护会话级咨询锁自动路由至 `direct_url`、将 `PgNotifyHub` 自动路由至 `listen_url`。

### 2. 全量零 `sqlx` SPI 与社区版↔专业版对齐契约（D1–D5）

在 `stravia-runtime-contract` 统一落地以下零驱动契约：

- **中性事务句柄（`ExtensionTx` + `DbValue` / `DbRow` / `DbError`）**：由 `stravia-db::PgExtensionTx` 在内部封装 `sqlx::Transaction<'_, Postgres>`，精确映射 PG SQLSTATE（含 `23505`、`23503`、`23502`、`23P01`、`40001`/`40P01`）。
- **`HostSchemaExtension`（取代 `HostMigrations`）**：保留 ADR-0110 物理双账本（社区版 `_stravia_migrations`、专业版 `_stravia_ee_migrations`），通过 detached 物理连接获取会话级咨询锁（`direct_url`）并声明托管的 `PartitionSpec`（含 `skewed_columns` 供 `PartitionMaintainer` 自动补发 `SET STATISTICS 1000`）。
- **`WindowPolicyHook`（取代 `WindowPolicyProvider`）**：读路径允许无锁内存快照零 DB 往返，Enforce 写路径通过 `&mut dyn ExtensionTx` 同事务钉住策略。
- **批量 `AttemptUsageHook::record_attempts`（取代同步单条 `AttemptUsageSink`）**：由社区版双级缓冲按 `100ms` 或 `256` 条批量幂等投递，配合专业版 16 分片写入算法与严格全局锁偏序彻底消除高并发写串行。
- **4 个只读 `CeDomainView`（D4：清零 13 处跨社区版原始 SQL）**：
  - `CeAdminAuthView::{verify_admin_session, verify_admin_session_in_tx}`；
  - `CeProjectView::{get_project, get_project_in_tx, list_projects_by_ids}`（支持同事务 `FOR SHARE` 防并发禁用/删除）；
  - `CeApiKeyView::{get_api_key_scope, get_api_key_scope_in_tx}`（覆盖 `expires_at`、`transparent_injection_enabled` 与同事务 `FOR SHARE`）；
  - `CePromptAdmissionView::verify_and_pin_admission`（同事务 `FOR KEY SHARE` 防并发删除竞争）。
- **锁定 `prompt_admissions(id TEXT PRIMARY KEY)` 非分区单列主键（D1）**：100% 保住专业版全部 **18 条跨社区版外键**（15 活跃 + 3 `[RESERVED]`，含 FK #15 `ee_js_executions.admission_id`）；同时在 `ResourceLifecycleHook` 增补同事务前置钩子 `before_key_deleted(&mut dyn ExtensionTx, key_id)`，在 FK #14 级联删行前原子将 256 MiB JS 快照入队 `ee_js_blob_gc`。
- **`ArtifactStore` 流式原始对象扩展（D5）**：在不破坏面向用户 `stravia://artifacts/{id}` 与 100 MiB 上限的前提下，增量追加 `put_stream` / `get_stream` / `delete_object`，由 `LocalArtifactStore` 承接专业版 256 MiB JS 快照外置并彻底移除原 `lock_pool: Option<PgPool>`（采用 `object_store 0.14.3` 附 3 项强制冒烟门禁与轻量手写回退）。
- **统一 `ReplicaLease`（D2）**：社区版 `stravia-db::PgReplicaLease` 基于 `replica_leases` 表实现统一副本身份与存活探测（TTL 30s，过期后拒绝 `heartbeat` 复活、须显式重新 `acquire`），由社区版崩溃恢复、`PartitionMaintainer` 多副本单活选举及专业版槽位/会话租赁共同消费。
- **`[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 三项中性扩展预留**：
  - `PrincipalScope`（结构化主体隔离作用域，禁止手拼分隔符，统一由 `canonical_storage_key()` 派生隔离键）；
  - `BillingReservationHook`（社区版默认零开销 `NoopBillingReservationHook`，Phase 2+ 专业版对接真充值钱包预占结算）；
  - `AuditEventWriter`（统一写入社区版按月分区 `audit_events`，零双写收口专业版 `ee_membership_audit`，强制执行成功同事务 `record_in_tx`、拒绝/失败独立短事务 `record_standalone`、`changes_json` 白名单脱敏与运行期禁止改删 4 条硬纪律）。

### 3. `PgNotifyHub`、`PartitionMaintainer` 运行器与 3 层测试夹具

- **`PgNotifyHub`**：单专职长连接复用 `LISTEN/NOTIFY`，关闭 `eager_reconnect(false)` 将重连移出 `select!` 保证 100% cancel-safe；停机时先主动释放广播发送端防止订阅者挂死并对底层连接关闭加短超时防 TCP 黑洞；统一 `listen()` 返回 `ListenStatus::{Active, QueuedForReconnect}` 消除重连期歧义。
- **`PartitionMaintainer` 运行器**：提供可取消后台循环 `run_until_shutdown`，结合 `ReplicaLease` 确定性选主与 detached 连接非阻塞咨询锁双重保证多副本单活执行 DDL；支持注入专业版 `PartitionSpec`、自定义逆向 FK `detach_order` 与 `dry_run`；自动善后 `inhdetachpending` 半卸载子表、新建子分区补发 `SET STATISTICS 1000` 并 `ANALYZE`、经 `pg_inherits` 仅对叶子子分区真实 GIN 索引调用 `gin_clean_pending_list`。
- **3 层 PG 18 测试夹具（`stravia-db::test_harness`，`feature = "test-harness"`）**：Layer 1 `TemplateDb`（进程内按 schema hash 只建 1 次 `builtin C.UTF-8` 模板库）、Layer 2 `IsolatedTestDb`（`CREATE DATABASE ... TEMPLATE ... STRATEGY = FILE_COPY` 瞬时克隆 + Drop 兜底回收）、Layer 3 `RollbackTestTx`（单连接强制回滚事务助手），零额外 crates.io 依赖，生产构建默认不编译。

## 权衡与风险

- **动态编解码边界成本**：`ExtensionTx` 使用 `DbValue`/`DbRow` 中性值枚举代替编译期 `sqlx::FromRow`，引入极少量值封装开销；因 `ExtensionTx` 仅用于跨层事务接缝（管理控制面、鉴权锁行与扩展迁移）而非高频扫描热点，收益远大于开销。
- **单活选举依赖租约时钟**：`PartitionMaintainer` 采用同角色活跃副本字典序首节点作为主持有者并叠加数据库非阻塞咨询锁防交接脑裂；若所有副本均未正确续期租约则不会执行维护，需在宿主启动时保持 `ReplicaLease` 心跳循环健康。

## 当前实测证据与未验证项

- **已实测通过**：`cargo tree --offline -p stravia-runtime-contract` 验证零数据库驱动依赖；在本地 PostgreSQL `18.7` 上实跑通过 `DbPool` 双通道分流、`apply_ce_baseline` / `apply_schema_extension`（含 18 条跨社区版外键验证）、`ExtensionTx` 全类型读写与 SQLSTATE 映射、4 个 `CeDomainViews`（含 `CeProjectView::get_project_in_tx` 与 `CePromptAdmissionView` 真实 `FOR SHARE` / `FOR KEY SHARE` 阻塞验证）、`PgNotifyHub` 断链 `QueuedForReconnect` 与 `shutdown` 即时关闭、`PartitionMaintainer` 叶子 GIN 清理 / 新分区 `SET STATISTICS 1000` + `ANALYZE` / `CE_MONTHLY_DETACH_ORDER` / `ReplicaLease` 多副本单活切换及 3 层测试夹具。
- **待后续 PR 闭环验证**：`stravia-core` 与专业版各业务 crate 全面切入上述 SPI（`PR-2.1..PR-2.3` 及 `EE-PR1..EE-PR4`）后的跨仓联合编译与端到端回归测试。
