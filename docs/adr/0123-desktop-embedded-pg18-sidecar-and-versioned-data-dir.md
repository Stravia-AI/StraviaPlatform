---
status: accepted
---

# ADR-0123: 桌面端首装全量内嵌精简 PostgreSQL 18 Sidecar 与版本化数据目录

本决策延续 [ADR-0102](0102-monorepo-worker-boundary-and-offline-entitlements.md) 与桌面端受管 Sidecar 进程树托管模式，配套 [ADR-0120](0120-unify-storage-on-postgresql-18-and-retire-sqlite.md) 确立社区版与专业版桌面端的 PostgreSQL 18 嵌入式交付方案：**全 6 个桌面平台统一采用首装全量内嵌的 CI 自构建精简官方 PostgreSQL 18 Sidecar**，Day-1 采用主版本号隔离的数据目录 `<data_dir>/pg-data/18/` 与原子状态文件 `pg-state.json`，并明确定义 `PgSidecarSupervisor` 与 `shutdown_desktop` 及 Windows `pause_for_update` 的精确生命周期联动契约。

## 背景

在统一服务端与桌面端存储至 PostgreSQL 18 时，桌面端必须同时满足四项硬约束：

1. **零双后端分叉**：不得出现「5 平台 PostgreSQL + Windows ARM64 SQLite」混合降级架构，否则 143 个文件的双 SQL 方言与行为分叉将被永久保留。
2. **安装包体积与依赖可控**：标准 PostgreSQL 发行包携带 ICU（36+ MiB）、readline、libxml、LLVM、Perl/Python/Tcl、客户端工具集与全部 contrib，解压体积过大且动态库依赖复杂，不适合直接打包进桌面安装器。
3. **跨平台零端口冲突与数据安全**：桌面用户环境存在非 ASCII 路径、杀毒/防火墙拦截、多实例误启动、强杀断电及 Windows 安装器覆写文件锁等复杂场景。
4. **未来跨大版本平滑演进**：PostgreSQL 数据目录与主版本号强绑定（如 18 → 19 无法原地直接挂载），若首日不隔离主版本路径，未来升级将被迫在用户数据根目录就地倒腾文件。

## 决策

### 1. 全 6 平台统一首装全量内嵌自构建精简官方 PG 18 Sidecar

- **覆盖范围**：`darwin-arm64`、`darwin-x86_64`、`linux-x86_64`、`linux-aarch64`、`windows-x86_64`、`windows-aarch64` 全 6 平台统一走 `PgSidecarSupervisor`，**首装全量内嵌于桌面安装包**（暂不拆 `updater` 独立引擎下载资产，保证离线首装即用）。
- **明确否决的替代路线**：
  - 否决 `theseus-rs/postgresql-binaries`（体积臃肿且外部构建链不可控）；
  - 否决 PGlite / WASIX（缺少原生并发进程模型、扩展兼容性与高吞吐稳定性）；
  - 否决任意平台的 SQLite 混合兜底。
- **精简裁剪、5 项官方 Contrib 与静态 `LZ4 1.10.0`**：
  - 仅保留 `postgres`、`initdb`、`pg_ctl`、必要 `share/postgresql` 与 **5 项官方 PostgreSQL 18 contrib**（`pg_stat_statements`、`btree_gin`、`btree_gist`、`pg_trgm`、`pg_prewarm`），剔除其余 contrib、`psql`/`pg_dump`、ICU、readline、libxml、LLVM、Perl/Python/Tcl、LDAP、PAM、NLS 与文档；
  - 静态链接 **`LZ4 1.10.0`**（BSD-2-Clause，`--with-lz4`）；
  - **Linux x86_64 最新 Phase 0 实测数据**（`chikage/pg18-sidecar-contrib-lz4` `a456398b7`）：**`16.66 MiB` 解压 / `5.58 MiB` `tar.zst -15` / `4.95 MiB` `tar.xz -3`**，零新增动态依赖（仍仅 5 个基础动态依赖）；
  - **6 平台交叉 CI 门禁约束**：目前其余 5 平台构建、6 平台交叉 CI 真机回归与 `check-worker-agpl.ts --check-pg-sidecar` 动态库白名单审计**正在进行中**；**在 6 平台 CI 全部验通 `CREATE EXTENSION btree_gin/btree_gist/pg_trgm` 与 `SET default_toast_compression = 'lz4'` 之前，桌面端运行时暂不开启 `default_toast_compression = 'lz4'` / `wal_compression = 'lz4'` 参数**，维持内置默认以防个别平台启动失败。

### 2. Day-1 版本化目录布局与 `pg-state.json` 契约

基于既有 `DataPaths` 的 `<data_dir>`，首日即建立主版本号隔离布局：

```text
<data_dir>/
├── instance.lock           # 单实例文件锁（由宿主首持、最后释放）
├── stravia.db.v1.bak       # SQLite 升级迁移后保留的只读归档备份（默认留存 ≥ 14 天）
├── pg-state.json           # 原子写入（.tmp -> fsync -> rename）的 Sidecar 状态元数据
├── pg-run/                 # 运行期瞬态目录（权限 0700，存放 Unix Socket / pid）
└── pg-data/
    └── 18/                 # 主版本号目录（未来 PG 19 并行创建 pg-data/19/ 后原子切换）
```

- **初始化与传输安全**：
  - 统一执行 `initdb --encoding=UTF8 --locale-provider=builtin --builtin-locale=C.UTF-8`（配合 Windows UTF-8 App Manifest 规避非 ASCII 用户名路径问题）；
  - Linux / macOS 仅监听 `0700` 权限 `<data_dir>/pg-run/` 下的 Unix Domain Socket（`listen_addresses = ''`），零端口冲突且无防火墙弹窗；
  - Windows 监听 `127.0.0.1` 启动期动态探测的空闲高端口，并采用每次启动进程内随机生成的 32 字节 `scram-sha-256` 临时口令（严禁硬编码密码或明文落盘持久口令）。
- **桌面低内存且高安全运行参数基线**：
  - `shared_buffers = 32MB`–`64MB`（宿主机 RAM ≥ 16 GiB 取 `64MB`）、`work_mem = 4MB`、`maintenance_work_mem = 32MB`、`effective_cache_size = 256MB`；
  - `max_connections = 12`–`16`（对齐 `stravia-db` `DesktopSidecar` 档位主池 `8–10`，预留 `PgListener` 与维护连接）；
  - `io_method = 'worker'`、`io_workers = 2`（跨 Linux/macOS/Windows 统一便携）、`random_page_cost = 1.1`、`enable_partitionwise_join = on`、`enable_partitionwise_aggregate = on`；
  - **持久化安全红线**：桌面端严禁关闭 `fsync = on`、`synchronous_commit = on`、`full_page_writes = on`，断电或强杀依赖 WAL 自动恢复保障零损坏。

### 3. `PgSidecarSupervisor` 生命周期、`shutdown_desktop` 与 Windows `pause_for_update` 联动

确立硬顺序：**嵌入式 PostgreSQL 18 是第一个启动、最后一个关闭（在 `InstanceLock` 释放前）的受管进程**。

- **进程树防孤儿**：复用桌面 Worker Sidecar 机制——Windows 绑定 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`），Linux 启用 `PR_SET_PDEATHSIG(SIGTERM)` + 独立进程组，macOS 监控子进程句柄；启动前检测异常残留 `postmaster.pid`，确认同路径残留进程后先 `pg_ctl stop -m fast` 清理。
- **`shutdown_desktop` 精确关闭序列**（`backend/apps/stravia-desktop/src/lib.rs`）：
  1. 停止初始化等待与 CLI 审批；
  2. 停止 `DesktopWorkerSupervisor` 与 `DesktopGatewayRuntime` HTTP 服务；
  3. 撤销 `NativeAdminSession`（此时 PostgreSQL 仍在线）；
  4. 执行 `gateway.shutdown().await`（排空批量用量缓冲、注销 `ReplicaLease`、关闭全部 `DbPool` 与 `PgListener`）；
  5. **新增步骤 5.5：`pg_sidecar.shutdown().await`**——执行 `pg_ctl stop -m fast -t 8` 触发干净 `CHECKPOINT` 并等待退出（超时 8 秒后降级 `-m immediate` 强杀兜底），原子更新 `pg-state.json.last_clean_shutdown_at`；
  6. 标记干净停机并释放 `InstanceLock`。
- **Windows `pause_for_update` 对称停启契约**（`backend/apps/stravia-desktop/src/product_update.rs`）：
  - 在 Windows NSIS/MSI 应用内更新覆写安装目录前，先按步骤 2–5 完整停止 Worker Sidecar、HTTP/Gateway 与 `pg_sidecar.stop_for_update()`，彻底释放 `postgres.exe` 与关联 `.dll` 文件句柄；若用户取消更新或安装失败，按对称启动序列自动拉起 `PgSidecarSupervisor` → `Gateway` → `WorkerSupervisor` 恢复运行。
- **未来大版本（PG 18 → PG 19）离线升级预留**：检测到 `pg-state.json.active_major < bundled_major` 时写入 `pending_major_upgrade`，初始化 `pg-data/19/` 并从 `pg-data/18/` 离线逻辑迁移校验后原子切换 `active_major`，旧目录保留只读兜底直至新版本首次干净启动确认。

## 权衡与风险

- **安装包体积增量**：首装全量内嵌使桌面安装包增加约 `5–6 MiB` 压缩体积（以 Linux x86_64 `5.58 MiB tar.zst -15` / `4.95 MiB tar.xz -3` 为参考），换取离线零外网下载、全平台行为 100% 一致与彻底清零 SQLite 双后端负债的收益。
- **桌面常驻内存预算**：通过 `shared_buffers = 32–64MB`、`max_connections = 12–16` 与 `io_workers = 2` 将空载与轻载常驻内存严格控制在可接受范围，但仍须在 6 平台真机上实测 RSS 基线。
- **Windows 路径与权限边界**：Windows 中文/空格用户名路径与安全软件扫描可能影响 `initdb` 耗时与文件锁释放速度，需在 Windows KVM E2E 中重点覆盖。

## 当前实测证据与未验证项

- **已实测通过**：Linux x86_64 精简 PG 18 Sidecar 构建（`chikage/pg18-sidecar-contrib-lz4` `a456398b7`）已验证 `16.66 MiB` 解压 / `5.58 MiB` `tar.zst -15` / `4.95 MiB` `tar.xz -3`、5 项官方 contrib + 静态 `LZ4 1.10.0` 及 5 个动态依赖基线；`stravia-db` 已实测 `DesktopSidecar` 档位连接池与 `builtin C.UTF-8` 能力探测。
- **待后续 PR 与 CI 闭环验证**：其余 5 个平台（`darwin-arm64`、`darwin-x86_64`、`linux-aarch64`、`windows-x86_64`、`windows-aarch64`）的交叉 CI 构建与真机回归、动态库白名单审计与桌面端 `lz4` 参数启用；`PR-3.3` 中 `PgSidecarSupervisor` 冷启动、强杀 WAL 恢复、应用内更新 `pause_for_update` 与 `stravia-win-e2e` Windows KVM 全链路验收。
