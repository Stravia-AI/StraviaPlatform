---
status: accepted
---

# ADR-0120: 统一服务端与桌面端存储至 PostgreSQL 18 并退役 SQLite

本决策延续 [ADR-0073](0073-cutover-to-single-baseline-schema.md) 确立的单基线建库切流范式，完成 [ADR-0092](0092-replace-multipart-artifact-upload-with-single-request.md) 暂缓的暂存上传表退役，并取代原有「服务端 PostgreSQL + 桌面端 SQLite + PostgreSQL 模式强制 Redis」的双存储架构：将社区版与专业版服务端及桌面端全部持久化统一收口至 **PostgreSQL 18**（强制内置 `C.UTF-8` 排序规则），通过单份 Clean-Slate 基线 `0001_baseline.sql` 与离线无损切流工具 `stravia-tools migrate-v2` / `verify-v2` 完成升级，彻底退役 SQLite 运行时依赖，同时取消 PostgreSQL 模式下对 Redis 的强制启动依赖。

## 背景

在现网 `origin/dev @ d1b661978` 基线上，双后端架构积累了显著的并发瓶颈与维护负债：

- **双 SQL 方言与历史迁移沉重**：现网包含 **114 张**业务表、**106 份** PostgreSQL 迁移（19,165 行）+ **106 份** SQLite 迁移（25,162 行）、**8,428 行** Rust 历史升级代码（含 13 段运行期升级钩子）、**10 个视图 / 37 个触发器 / 30 个存储函数**、**5 条遗留 `NOT VALID` 约束**与 **4 个冗余重复索引**；SQLite 代码牵连全仓 **143 个 `.rs` 文件**（其中 `storage/sqlite/` 达 12,454 行）。
- **全局串行锁扼杀多副本吞吐**：现网存在 `connect_with_serial_writer` 单写连接池、**5 类硬编码咨询锁（25+ 处）**与 **4 类 `LOCK TABLE`（11 处）**，跨租户全局串行化写入，且保留期大范围 `DELETE` 触发严重 MVCC 与 VACUUM 风暴。
- **强制外部 Redis 抬高部署门槛**：现网 PostgreSQL 模式在 `gateway/runtime.rs:44-48` 硬拒绝无 `cache.redis_url` 启动，且 `RedisCache` 使用进程随机 UUID 命名空间并不提供跨副本共享，同时导致 `RuntimeConfig` 在 PostgreSQL 模式下被直接禁用。

## 决策

### 1. 统一 PostgreSQL 18 基线 Schema（`0001_baseline.sql`）

- **强制排序规则契约**：所有服务端外部库与桌面端内置库初始化强制采用 `--encoding=UTF8 --locale-provider=builtin --builtin-locale=C.UTF-8`，彻底杜绝跨操作系统（Linux glibc / macOS / Windows）排序漂移与索引损坏，同时消除桌面端 36+ MiB ICU 运行时体积。
- **Clean-Slate 94 张逻辑核心表**：经对旧 114 张表逐表双射核算，社区版基线精确收敛为 **93 张 Phase 1 活跃表 + 1 张 `[RESERVED]` 按月分区统一操作记录 `audit_events` = 94 张逻辑核心表**（另含 1 序列 `vendor_plugin_check_seq`），实现 **0 触发器 / 0 视图 / 0 存储函数 / 0 `NOT VALID` 约束 / 0 冗余索引**，完成 `artifact_uploads` / `artifact_upload_parts` 退役。
- **17 张声明式范围分区表（0 `DEFAULT` 分区）**：12 张按日共分区表（`PARTITION BY RANGE (partition_day)`，覆盖观测、事件、脱敏复用与历史全文检索）与 5 张按月分区表（`billing_entries`、`provider_allowance_samples`、`worker_telemetry_buckets`、`worker_telemetry_gpu_buckets`、`audit_events`）。全部 17 张父表**严禁定义 `DEFAULT` 分区**（避免阻塞 PG 18 `DETACH PARTITION ... CONCURRENTLY`），基线通过幂等匿名 `DO $$` 块预建 123 张初始子表，运行期由 `stravia-db::PartitionMaintainer` 滚动预建与按逆向 FK 顺序 O(1) 并发卸载。
- **清零全部全局咨询锁与 `LOCK TABLE`**：移除 `connect_with_serial_writer` 单写池及全部 5 类硬编码咨询锁与 4 类 `LOCK TABLE`，分别替换为 `IDENTITY (CACHE 64)` + `commit_xid XID8`、唯一表达式索引、按主键有序行锁、`gc_candidate_at + FOR UPDATE SKIP LOCKED` 与 `RETURNING OLD/NEW`。

### 2. 扩展红线、5 项官方 Contrib 与 PG 18 原生优化

- **零第三方外部扩展，标准依赖 5 项官方 PostgreSQL 18 Contrib + 静态 `LZ4 1.10.0`**：
  - 严禁引入 `pgvector`、TimescaleDB、Citus、PGroonga、pg_search、pg_cron/pg_partman 等第三方或非官方扩展（未来记忆子系统如需向量能力，将按独立 `stravia_memory.*` Schema 与 `HostSchemaExtension` 延后按需挂载）。
  - 正式采纳 5 项随官方源码发布的 PostgreSQL License contrib：`btree_gin`（`history_search_*` 复合 GIN 租户/主体隔离）、`btree_gist`（PG 18 原生时态唯一约束 `WITHOUT OVERLAPS`）、`pg_trgm`（`model_changes.search_text` 三元组检索）、`pg_stat_statements`（服务端慢查询归一化监控）、`pg_prewarm`（热点索引预热）。
  - 桌面端精简 Sidecar 已在 Linux x86_64 实编静态链接 `LZ4 1.10.0`（BSD-2-Clause，详见 [ADR-0123](0123-desktop-embedded-pg18-sidecar-and-versioned-data-dir.md)），服务端直接采用 `default_toast_compression = 'lz4'` 与 `wal_compression = 'lz4'`，桌面端待 6 平台交叉 CI 真机回归验通后再开启 `lz4` 参数。
- **PG 18 原生特性与 P0/P1 调优基线**：
  - `uuidv7()` 用于 5 张高频追加表主键/事件 ID；`GENERATED ALWAYS AS (...) VIRTUAL` 克制用于 3 个只读派生列（绝不对 `VIRTUAL` 列建索引）；
  - `WITHOUT OVERLAPS`（`tstzrange` + `btree_gist`）原生守护 `provider_cost_plans` 与 `provider_allowance_suspensions` 时态不重叠；
  - `api_keys`（`uq_api_keys_token`）与 `projects`（`PRIMARY KEY`）采用 `INCLUDE` 覆盖索引实现 `Index Only Scan (Heap Fetches: 0)`，刻意排除高频变更/大字段保护 HOT 更新；
  - `history_search_interactions` / `history_search_segments` 复合 GIN 配置 `fastupdate = on, gin_pending_list_limit = 512`，由 `PartitionMaintainer` 通过 `pg_inherits` 仅对**叶子子分区真实 GIN 索引**调用 `gin_clean_pending_list($1::regclass)`（严禁对分区父表虚拟索引调用）；
  - 仅对经源码核实的预压缩/密文 `BYTEA` 列启用 `SET STORAGE EXTERNAL`（明文 JSON 列如 `vendor_private_state.payload` 保持 `STORAGE EXTENDED`）；
  - `audit_events` 等只追加表配置 `BRIN (occurred_at) WITH (pages_per_range = 32, autosummarize = on)`；高倾斜列配置 `CREATE STATISTICS` 与 `SET STATISTICS 1000`，并由 `PartitionMaintainer` 对新创建子分区自动补发 `SET STATISTICS 1000` 并执行 `ANALYZE`；
  - `synchronous_commit` 分级：账单/账本/审计/控制面强制 Tier A（`on`），纯观测/遥测/汇总批写可走 Tier B（`SET LOCAL synchronous_commit = off`），60 秒滑动限流表 `rpm_window_counters` 采用 Tier C `UNLOGGED` 表（崩溃按 fail-open 语义自动清空重建）。

### 3. 去强制 Redis、应用层快照与 `RuntimeCache` 分阶段演进

- **取消 PostgreSQL 模式强制 Redis 依赖**：移除启动强校验；通过 **`arc-swap 1.9.5`**（无锁只读配置与路由快照）+ `PgNotifyHub`（`LISTEN/NOTIFY` 失效广播）+ `ReplicaLease`（多副本存活租约）+ `ephemeral_auth_flows` / `rpm_window_counters` / `worker_replica_routes` 实现无外部缓存的多副本完备性。文档中可选外部 L2 缓存表述统一为「Valkey / Redis-compatible」（仅在规模跨过量化阈值后按需启用）。
- **`RuntimeCache` 边界裁决**：**Phase 1 保留现行 `LocalCache`（`TinyUFO`）内核不变**以严控 PG 18 主迁移变量；Phase 1 完成后通过独立专项 PR 执行「静动分离（剥离 4 个静态/极小域至 `ArcSwap`）+ 动态层迁移至 **`quick_cache 0.8.0`**（MIT，净增 0 个 `Cargo.lock` 第三方依赖，原生 `Lifecycle::RequestState` 锁外同步 Drop）」，彻底移除 `TinyUFO` 与 190 行跨仓本地补丁；若在 16 MiB 极小预算基准测试中发现 `quick_cache` 按分片均分 `weight_capacity` 导致超大单条 `MaterializedGeneration` 拒收率超标且无法通过调整默认预算或分片数解决，则动态层回退至约 250–350 行自研分片/单锁 S3-FIFO（同样零补丁、零 `crossbeam-epoch`、零新增依赖）。
- **对象存储流式扩展（`object_store 0.14.3` 3 项合并前强制冒烟门禁）**：在 `PR-2.3` 采纳 `object_store 0.14.3`（仅宿主端引入、不进入 `wasm32-wasip2`）配合 `ArcSwap` 复用 S3 客户端实现 256 MiB 流式读写；合并前须实测通过 3 项硬门禁：① `default-features = false, features = ["aws-base", "reqwest", "aws-lc-rs"]` 与 `reqwest/rustls-no-provider` + 补丁 `rustls@0.23.48` 零 CryptoProvider 冲突；② 保留 `.no_proxy()`、`redirect::Policy::none()`（防 SSRF）、Path-Style 与 `(storage_endpoint, storage_bucket)` 校验；③ `aarch64-pc-windows-msvc` 实编过。任一门禁不通过时立即回退至 `ArcSwap` 复用 `reqwest::Client` 的轻量手写 S3 Multipart，不阻塞下游。

### 4. `[RESERVED]` 预留边界与服务端上线前运维闭环

- **`[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 预留规范**：
  - 社区版在 `projects`、`billing_entries`、`usage_rollups_15m`、`spend_ledgers`、`rpm_window_counters` 预留中性多项目与外部终端用户维度（`tenant_id`、`end_user_id`、`billing_scope_kind/id`、`owner_kind/scope = 4/5`），且社区版 `projects` 对专业版零感知（严禁出现 `ee_user_pools` 外键或 `user_pool_id` 列）；
  - 专业版独立基线 `ee_0001_baseline.sql` 总计 **46 张表（34 张 Phase 1 活跃业务表 + 11 张 `[RESERVED]` 多项目用户池、多绑外部身份与真充值钱包预留业务表 = 45 张业务表，加 1 张独立账本 `_stravia_ee_migrations` = 46 表，其中含 3 张按月声明式范围分区父表与 18 条跨社区版外键）**；原 `ee_membership_audit` 零双写收口至社区版按月分区表 `audit_events`；
  - 上述预留资产在 Phase 2+ 正式立项前零运行期写入、零 UI 暴露、零外部 OAuth/支付回调。
- **服务端上线前必配 2 项生产基础设施（桌面端均不需要）**：
  1. **`PgBouncer >= 1.26.2`**（ISC 许可）：业务 OLTP 主池走 `transaction` 模式（`max_prepared_statements = 256/512`），`PgNotifyHub` 与启动迁移/维护会话级咨询锁经 `stravia-db` 预留的 `listen_url` / `direct_url` 绕过 `transaction` 池直连或走独立 `session` 端口；
  2. **`pgBackRest >= 2.58`**（MIT 许可，支持 PG 18）：开启连续 WAL 归档至独立隔离 S3 桶（严禁与 Artifact 业务桶混用），配置每周全量 + 每日增量与 **14–30 天 PITR 窗口**，放量前须在隔离测试库完成至少 1 次 PITR 恢复演练。

### 5. 离线无损切流与不可重算历史数据保护

- 放弃在线双写与维护 106 份历史升级代码，提供离线 CLI `stravia-tools migrate-v2`（路径 A：存量 PG 15/16/17 → PG 18；路径 B：存量 SQLite `stravia.db` → PG 18）与强校验 `stravia-tools verify-v2`。
- 对 **6 张不可重算历史表**（`api_key_spend`/`project_spend`/`user_spend` → `spend_ledgers`、`stats_usage_buckets` → `usage_rollups_15m`、`stats_model_breakdown_archive` + 未折算 `stats_model_facts` → `model_rollups_15m`、`instance_window_counts`）实施强制全量无损迁移与聚合和 + 规范化 SHA-256 核验；T0–T3 阶段保留旧库只读冻结备份（桌面端 `stravia.db.v1.bak` 默认保留 ≥ 14 天），进入 T4 清理旧备份后不可降级回 v1。

## 权衡与风险

- **离线切流窗口**：存量版本升级至 PG 18 基线需要短暂停写窗口运行 `migrate-v2` + `verify-v2`，换取永久清零 212 份历史迁移、8,400+ 行升级代码与双 SQL 方言分叉的长期收益。
- **PG 18 最低版本要求**：服务端外部库须升级至 PostgreSQL 18+；桌面端通过首装全量内嵌精简 PG 18 Sidecar 对用户透明屏蔽环境差异。
- **`UNLOGGED` 限流表边界**：`rpm_window_counters` 在主库崩溃或主备切换后会清空，60 秒滑动限流按预期 fail-open 并在 1 分钟内自动预热，不可用于金融计费或硬配额账本。

## 当前实测证据与未验证项

- **已实测通过**：本地隔离原生 PostgreSQL `18.7`（`builtin C.UTF-8`）上直接执行社区版 `0001_baseline.sql` 与专业版 `ee_0001_baseline.sql` 联立建表 0 报错；验证 5 项官方 contrib 可用性、0 `NOT VALID`、18 条跨社区版外键、`uuidv7()`、`VIRTUAL` 列、`WITHOUT OVERLAPS`、`INCLUDE` 覆盖索引 `Index Only Scan (Heap Fetches: 0)`、复合 GIN + 叶子索引 `gin_clean_pending_list`、`SET STORAGE EXTERNAL`、17+3 张分区表非事务 `DETACH PARTITION CONCURRENTLY`。
- **待后续 PR 闭环验证**：`PR-2.1..PR-4.3` 的全仓业务 Store 切流与 SQLite 清理、`object_store 0.14.3` 3 项冒烟门禁、`migrate-v2`/`verify-v2` 端到端压测、服务端 `PgBouncer >= 1.26.2` 与 `pgBackRest >= 2.58` PITR 恢复演练，以及 Phase 1 后独立 PR 的 `quick_cache 0.8.0` 迁移与基准回归。
