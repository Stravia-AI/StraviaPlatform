# PostgreSQL 18 桌面 Sidecar — Phase 0 实测报告与打包/宿主改造规格

**关联事项**：Item #358 / Item #369
**状态**：Phase 0 工具链落地（含 5 项官方 contrib + 静态 `liblz4`）+ Forgejo 6 平台交叉构建 7/7 全绿与门禁/供应链加固完成（待真机运行期冒烟）
**基准版本**：
- PostgreSQL `18.7`（官方源码 `postgresql-18.7.tar.bz2`，SHA-256 `441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd`）
- LZ4 `1.10.0`（官方源码 `lz4-1.10.0.tar.gz`，SHA-256 `537512904744b35e232912055ccf8ec66d768639ff3abe5788d90d792ec5f48b`，BSD-2-Clause，默认静态编译链接）

---

## 1. 既定架构决裁与红线

1. **全形态统一存储引擎**：社区版与专业版的服务端和桌面端统一采用 **PostgreSQL 18**。
2. **首装全量内嵌**：桌面端直带 CI 自建的精简 PostgreSQL 18 Sidecar，不拆 `updater` 独立资产；Day-1 预留 `pg-data/<major>/` 与 `pg-state.json` 布局以便未来跨主版本升级。
3. **三条不可违背的红线**：
   - **严禁直接打包 `theseus-rs` 预编译包**：存在 GPL-3.0 `readline` 污染、macOS `minos=15.0` 兼容性缺陷以及 Windows ARM64 缺 VC 运行时问题。
   - **禁用 PGlite / WASIX**：不支持多连接并发与原生持久化/恢复语义。
   - **严禁「5 平台 PG + Win ARM64 SQLite」混合兜底**：所有 6 个桌面目标统一内嵌自建 PG 18。
4. **最小构建、白名单官方 contrib 与原生排序规则**：
   - 强制禁用：`icu`、`readline`、`libxml`、`libxslt`、`llvm`、`plpython`、`plperl`、`pltcl`、`gssapi`、`pam`、`systemd`、`ldap`、`bonjour`、`bsd_auth`、`selinux`、`libcurl`、`libnuma`、`liburing`、`nls`、`dtrace`、`docs`、`docs_pdf`、`tap_tests`、`uuid=none`、`ssl=none`、`zstd=disabled`。
   - 显式启用 **`-Dlz4=enabled`**（`liblz4 1.10.0`，SPDX `BSD-2-Clause`，供 `default_toast_compression = 'lz4'`、`wal_compression = 'lz4'` 与 `pg_dump --compress=lz4` 使用）：默认由 `build.py` 从 SHA-256 校验的官方源码按 6 目标原生/交叉工具链编译静态库（Unix `liblz4.a` / Windows MSVC `liblz4.lib`，带 `-DXXH_NAMESPACE=LZ4_`），通过 `--pkg-config-path`（指向精确静态库路径）与 `--cmake-prefix-path`（暴露 `LZ4::lz4_shared STATIC IMPORTED`）供 Meson 发现，确保 0 外部 `liblz4` 动态库依赖、0 Homebrew 泄漏、Windows ARM64 `x64_libs == 0`。
   - 正式放开 **5 项官方 PG 18 `contrib` 扩展白名单**（PostgreSQL 许可，零第三方外部扩展；`build.py` 仅配置并编译这 5 项，`prune_and_pack.py` 与 `check_native_licenses.py` 双重白名单拦截其余非白名单 contrib）：
     - `pg_stat_statements`（SQL 执行统计，支持 `shared_preload_libraries='pg_stat_statements'`）
     - `btree_gin`（标量 + 数组/JSONB 复合 `GIN` 索引）
     - `btree_gist`（支持 PG 18 原生时间区间 `WITHOUT OVERLAPS` 主键/唯一约束）
     - `pg_trgm`（三元组模糊检索）
     - `pg_prewarm`（共享缓冲区预热）
   - 初始化统一使用 PG 18 原生内置排序规则：`--encoding=UTF8 --locale-provider=builtin --builtin-locale=C.UTF-8 --data-checksums`，彻底消除操作系统 libc / ICU 版本升级导致的索引损坏风险。
   - 最小运行集保留：7 个核心可执行文件（`postgres`、`initdb`、`pg_ctl`、`pg_isready`、`pg_dump`、`pg_restore`、`pg_checksums`）、`libpq`、`plpgsql`、`dict_snowball`、上述 5 项白名单官方 contrib 模块与扩展 SQL/control、UTF-8 编码转换模块（`utf8_and_*`）以及 `timezone` / `timezonesets` / `tsearch_data`。

---

## 2. 本机 Linux x86_64 真实编译、裁剪与许可门禁实测数据

### 2.1 编译环境与构建耗时

- **宿主机**：Linux x86_64（64 核），编译工具链通过本地 `/nix/store` 注入（未修改系统或仓库 `flake.nix`）：`clang 21.1.8`、`meson 1.10.2`、`ninja 1.13.2`、`bison 3.8.2`、`flex 2.6.4`、`perl 5.42.3`、`zlib 1.4`、`patchelf 0.15.2`。
- **源码验签**：
  - `postgresql-18.7.tar.bz2` 实测 SHA-256 与官方一致（`441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd`）；
  - `lz4-1.10.0.tar.gz` 实测 SHA-256 与锁定值一致（`537512904744b35e232912055ccf8ec66d768639ff3abe5788d90d792ec5f48b`）。
- **静态 LZ4 + 过滤白名单 contrib 全量构建与安装耗时**：**56 秒**（因不再编译其余 50+ 个不需要的 contrib 模块，总耗时反而低于原 58 秒；未裁剪安装目录 `stage-linux-x86_64/pg18` 体积 35 MiB，仅含 `plpgsql` + 5 项白名单 contrib）。

### 2.2 裁剪后真实体积与压缩对照（含 5 项官方 contrib + 静态 LZ4 vs 原基线）

> 注：本机 NixOS 环境下，为验证 `$ORIGIN/../lib` 彻底自包含重定位，测试产物一并打包了 `libz.so.1`（~110 KiB）；在标准 Linux 发行版 CI 上可按需随包或链接系统 `libz.so.1`。

| 变体 | 文件条目数 | 原生二进制/库数 | 解压净字节数 | 磁盘块占用 (`du -sh`) | `tar.zst` (`zstd -15`) | `tar.xz` (`xz -3`) |
|---|---:|---:|---:|---:|---:|---:|
| **当前推荐默认（5 contrib + 静态 LZ4，全量 `utf8_and_*`）** | **721** (+37) | **32** (+4) | **16.66 MiB** (17,470,651 B，+0.82 MiB) | **20 MiB** | **5.58 MiB** (5,856,101 B，+0.24 MiB) | **4.95 MiB** (5,193,068 B，+0.21 MiB) |
| 原基线（仅 `pg_trgm`、无 LZ4，全量 `utf8_and_*`） | 684 | 28 | 15.84 MiB (16,731,503 B) | 19 MiB | 5.34 MiB | 4.74 MiB |
| 当前精简编码集（5 contrib + 静态 LZ4，`--minimal-encodings`） | **711** (+37) | **22** (+4) | **15.36 MiB** (16,102,347 B，+0.82 MiB) | **18 MiB** | **5.23 MiB** (5,481,140 B，+0.23 MiB) | **4.66 MiB** (4,890,716 B，+0.21 MiB) |
| 原基线精简编码集（仅 `pg_trgm`、无 LZ4） | 674 | 18 | 14.54 MiB | 17 MiB | 5.00 MiB | 4.45 MiB |

> **选型结论**：同步编入 5 项官方 contrib 与静态 `liblz4 1.10.0` 后，`tar.zst -15` 仅增重 **+0.24 MiB**（5.34 → **5.58 MiB**），`tar.xz -3` 仅增重 **+0.21 MiB**（4.74 → **4.95 MiB**），解压净体积仅增重 **+0.82 MiB**（15.84 → **16.66 MiB**）。全量 `utf8_and_*` 与精简编码集仍仅差 0.35 MiB，建议维持默认全量 `utf8_and_*`。

### 2.3 原生依赖与许可门禁实扫结果

对裁剪并重写 `$ORIGIN` `RUNPATH` 后的 `runtime-full` 运行 `python3 scripts/pg-sidecar/check_native_licenses.py`：

- **扫描对象**：**32 个** ELF 可执行文件与共享库（7 个 `bin/*`、`lib/libpq.so.5.18`、`lib/libz.so.1`、23 个 `lib/postgresql/*.so`，含 `plpgsql`、`dict_snowball`、5 项白名单 contrib 与 16 个 `utf8_and_*`）。
- **全部唯一 `DT_NEEDED` 依赖（维持仅 5 项，0 新增动态依赖）**：
  - `libc.so.6`
  - `libm.so.6`
  - `libpthread.so.0`
  - `libpq.so.5`（解析至 `$ORIGIN/../lib/libpq.so.5`）
  - `libz.so.1`（解析至 `$ORIGIN/../lib/libz.so.1`）
  - 注：`liblz4 1.10.0` 已静态链接进 `postgres` 与 `pg_dump`（`#define USE_LZ4 1`、`#define HAVE_LIBLZ4 1`），无 `liblz4.so.1` 外部运行时依赖；许可门禁默认强制静态 LZ4（拒绝动态 `liblz4` 依赖回归，仅显式传 `--allow-dynamic-lz4` 时按 `BSD-2-Clause` 审慎放行无泄漏动态/app-local `liblz4`）并严格阻断宿主机路径泄漏与 PE 架构混包。
- **SPDX / THIRD-PARTY NOTICES（产物内 `NOTICE` & `manifest.json`）**：
  - `PostgreSQL`（PostgreSQL 18.7 Core + 5 项官方 contrib：`pg_stat_statements`、`btree_gin`、`btree_gist`、`pg_trgm`、`pg_prewarm`）
  - `BSD-2-Clause`（LZ4 `1.10.0`，Copyright (c) 2011-2020, Yann Collet）
  - `Zlib`（zlib）
  - `LicenseRef-Microsoft-VC-Redist`（仅 Windows app-local `vcruntime140*.dll`）
- **门禁结果**：`PASSED: 0 license/dependency violations.`
  - **0** `readline` / **0** `iconv` / **0** `icu` / **0** `libstdc++` / **0** `llvm` / **0** `systemd` / **0** `krb5` / **0** `libxml` / **0** `pam` / **0** `ldap` / **0** `openssl` / **0** `libcurl` / **0** `liburing` / **0** `libnuma`；
  - **0** 非白名单 contrib 模块或 `.control` 文件；
  - **0** 宿主机绝对路径 `RUNPATH` 泄漏（所有 ELF 均为 `$ORIGIN/../lib` / `$ORIGIN` / `$ORIGIN/..`）。

---

## 3. PG 18.7 运行时、故障恢复与 106 迁移全量回放实测

运行参数统一为桌面端目标基线：
`shared_buffers=32MB`, `max_connections=20`, `work_mem=4MB`, `jit=off`, `synchronous_commit=on`, `full_page_writes=on`, `listen_addresses=''`（私有 `0700` `AF_UNIX` socket），初始化 `--encoding=UTF8 --locale-provider=builtin --builtin-locale=C.UTF-8 --data-checksums`。

### 3.1 性能、内存与可靠性指标汇总

| 测试项 | 实测结果 | 说明与关键观察 |
|---|---|---|
| **服务端版本与排序规则** | `PostgreSQL 18.7 (clang-21.1.8)` | `data_checksums=on`、`datlocprovider='b'`、`datlocale='C.UTF-8'`、`encoding='UTF8'` |
| **`initdb` 耗时与空库体积** | **1,005.6–1,700.4 ms** / **38.18 MiB** (40,038,129 B) | 首次安装初始化在 1–2 秒内完成 |
| **3 次冷启动至 `SELECT 1`** | **53.66 ms / 44.17 ms / 44.18 ms**（首次热缓存轮次 29.9 / 29.3 / 28.6 ms） | 均 < 60 ms，对桌面启动几乎零感知 |
| **空闲态内存**（0 连接） | **PSS 15.97 MiB** / RSS 55.52 MiB（9 进程） | 物理独占内存极低（`smaps_rollup` 汇总整棵进程树） |
| **20 个空闲连接**（满池） | **PSS 45.03 MiB** / RSS 282.73 MiB（29 进程） | 单连接增量 PSS 约 **1.45 MiB** |
| **16 并发持续混合读写**（2.5s / 17,704 查询） | **峰值 PSS 57.68 MiB** / RSS 312.07 MiB（25 进程）；均延 **2.26 ms**，P99 **14.16 ms** | 稳定可控，远低于桌面端内存红线 |
| **`SIGTERM`（Smart Shutdown）** | 存在 1 个空闲连接时**阻塞 > 1s 不退出**；连接关闭后 63.47 ms 退出 | **验证关键陷阱**：`PgSidecarSupervisor` 严禁将 `SIGTERM` 用作普通停服信号 |
| **`SIGINT`（Fast Shutdown）** | 5 个空闲连接存活时 **113.58 ms** 断开并干净退出（`rc=0`） | 推荐作为 Unix 侧 `PgSidecarSupervisor` 主优雅停服信号 |
| **`pg_ctl -m fast stop`** | 5 个空闲连接存活时 **101.44 ms** 干净退出 | Windows 与 CLI 侧标准优雅停服手段 |
| **`SIGKILL` 整棵进程树崩溃恢复** | 重启至 `SELECT 1` **459.72 ms**；已提交 1,000 行 100% 完好；未提交事务自动回滚 | `pg_checksums --check` 扫描 950 文件 / 2,816 块，耗时 **13.31 ms**，**Bad checksums: 0** |
| **中文 + 空格路径 + 短路径 `AF_UNIX`** | `程序 目录/pg18 运行时` + `用户 数据/Stravia 桌面/pg-data/18` + 44 字节 socket (`<108B`) | `initdb`、启动（29.31 ms）、中文表读写、停服 100% 通过 |

### 3.2 本仓 106 个 PostgreSQL 迁移全量回放 + PG 18 特性验证

- **回放范围**：`backend/crates/stravia-core/migrations/postgres/` 下全部 **106 个**迁移文件（`0001_baseline.sql` 至 `0110_tool_child_deliveries.sql`）。
- **模拟 Rust 启动钩子**：仅在 `0007_history_items.sql` 后执行 `turn_chain::upgrade::convert_history_postgres`（`backend/crates/stravia-core/src/turn_chain/upgrade.rs:226-228`）的 3 条历史表清理 DDL（`DROP TABLE IF EXISTS turn_chain_legacy_refs`, `DROP TABLE IF EXISTS turn_chain_legacy_contents`, `ALTER TABLE turn_chain_nodes DROP COLUMN legacy_payload`）；未跳过或修改任何 SQL 迁移语句。
- **回放结果**：**106 / 106 零报错全通过**，总耗时 **1,377.27 ms**，最终产出 **115 张表、10 个视图、45 个触发器**。
  - **兼容性确认**：PostgreSQL 18 + `builtin C.UTF-8` 对本仓全部现有 PostgreSQL 迁移 100% 兼容，无语法废弃或排序规则冲突。
- **专项特性验证**：
  - `pg_trgm`（`CREATE EXTENSION pg_trgm` + `GIN (gin_trgm_ops)`）：`similarity(...) = 0.4706`，通过；
  - `TIMESTAMPTZ`（`AT TIME ZONE 'Asia/Shanghai'`）：`'2026-06-15 16:30:01'`，自带 `timezone/` 数据完好；
  - `JSONB`（`@>` + `GIN` 索引）：500 / 500 命中；
  - `tsvector + GIN`（`to_tsvector('english', ...)` 触发 `dict_snowball.so` + `tsearch_data/english.stop`）：500 / 500 命中；
  - `PARTITION BY RANGE`：分区路由与分区查询命中；
  - `builtin C.UTF-8` 大小写映射：`upper('stravia 桌面端 café') = 'STRAVIA 桌面端 CAFÉ'`；
  - `LISTEN / NOTIFY`：跨连接实时送达 `'hello-pg18'`。
- **`pg_dump` / `pg_restore` 往返实测**（106 迁移全 schema + 500 条样本数据）：
  - `pg_dump -Fc`：耗时 **184.01 ms**，备份体积 **473.12 KiB**（484,477 B，触发 `zlib` 压缩）；
  - `pg_restore --no-owner --no-privileges`：耗时 **3,246.46 ms**，还原后校验 115 张表、10 个视图、45 个触发器及 500 条样本数据 100% 一致。

### 3.3 Item #369 专项实测：5 项官方 contrib 扩展 + LZ4 压缩（Linux x86_64）

在清空 `LD_LIBRARY_PATH` 的隔离临时实例上启动裁剪后的 `runtime-full`（`--locale-provider=builtin --builtin-locale=C.UTF-8 --data-checksums`，启动参数 `-c shared_preload_libraries=pg_stat_statements -c default_toast_compression=lz4 -c wal_compression=lz4`）：

| 验证项 | 实测结果 | 证据 |
|---|---|---|
| 可用扩展白名单 | **仅 6 项**（`plpgsql` + 5 项白名单 contrib），0 多余扩展 | `pg_available_extensions` 仅含 `btree_gin 1.3`、`btree_gist 1.8`、`pg_prewarm 1.2`、`pg_stat_statements 1.12`、`pg_trgm 1.6`、`plpgsql 1.0` |
| 5 项 `CREATE EXTENSION` | **5 / 5 全部成功** | `pg_extension` 版本均就绪 |
| `btree_gin` 复合 `GIN` 索引 | **通过** | `CREATE INDEX ... USING gin (tenant_id, kind, tags)`；`EXPLAIN` 命中 `Bitmap Index Scan on idx_gin_events_composite`，查询命中 14 行 |
| `btree_gist` + PG 18 `WITHOUT OVERLAPS` | **通过** | `PRIMARY KEY (room_id, during WITHOUT OVERLAPS)` 正常插入 3 条非重叠区间，重叠区间 `[2026-01-04,2026-01-07)` 被精准拦截（`SQLSTATE 23P01`） |
| `default_toast_compression = 'lz4'` | **通过** | 61,501 B 文本写入后 `pg_column_compression(body) = 'lz4'`，落盘压缩至 **300 B** |
| `wal_compression = 'lz4'` | **通过** | `SHOW wal_compression = 'lz4'`；`CHECKPOINT` 后执行 `UPDATE` 触发全页写（FPW），10 行回读内容与 `lz4` 压缩一致 |
| `pg_dump -Fc --compress=lz4` + `pg_restore` | **通过** | 导出 `backup.lz4.dump`（37,493 B）并还原至新库，50 行文档与 `lz4` 压缩 100% 一致 |
| `pg_trgm` / `pg_prewarm` / `pg_stat_statements` | **全部通过** | `similarity(...) = 0.7500`；`pg_prewarm('lz4_docs') = 3` 块；`pg_stat_statements` 记录 31 条语句 / 33 次调用 |
| 停服与校验和 | **通过** | `pg_ctl -m fast stop` 干净退出；`pg_checksums --check` 扫描 1,282 文件 / 4,026 块，**Bad checksums: 0** |

---

## 4. Phase 0 工具链资产清单

| 路径 | 职责 |
|---|---|
| `scripts/pg-sidecar/build.py` | 6 目标统一 Meson 构建驱动；强制注入全部禁止项，拒绝非法 `--extra-meson-arg`；默认启用 `-Dlz4=enabled` 并从 SHA-256 校验官方源码为目标架构静态编入 `liblz4`（Unix `liblz4.a` + `liblz4.pc` / Windows MSVC `liblz4.lib` + `lz4Config.cmake`）；通过作用域过滤 `contrib/meson.build` 仅构建 5 项白名单官方 contrib 并在结束后完整还原；macOS 强制 `MACOSX_DEPLOYMENT_TARGET=11.0`；Windows 自动注入 UTF-8 + `longPathAware` Manifest |
| `scripts/pg-sidecar/prune_and_pack.py` | 按白名单裁剪最小运行集（保留 5 项官方 contrib 共享库、`.control` 与 `.sql`，剔除其余未列出的 contrib/测试/头文件）、重写 Linux `$ORIGIN` `RUNPATH` / macOS `@loader_path` install name、打包 Windows app-local `vcruntime140*.dll`、生成含 SPDX 摘要与完整 BSD-2-Clause `LZ4` 声明的 `NOTICE` 与逐文件 SHA-256 `manifest.json`、输出 `.tar.zst` / `.tar.xz` / `.zip` 及 `.sha256` |
| `scripts/pg-sidecar/check_native_licenses.py` | 跨平台 ELF / Mach-O / PE 原生库许可与路径门禁（内置纯 Python 解析器）；审慎放行 `liblz4`（BSD-2-Clause，静态或无泄漏动态/app-local）与 5 项白名单官方 contrib，强阻断 GPL/重型依赖、未列入白名单动态库与非白名单 contrib 模块/`.control`、宿主机绝对路径 `RUNPATH`/install name、macOS `minos > 11.0` 以及 Windows PE 架构混包（`--expected-pe-machine arm64` 强制 `x64_libs == 0`） |
| `scripts/pg-sidecar/test_pg_sidecar.py` | 覆盖 6 目标 `-Dlz4=enabled` 构建矩阵、非法参数与版本格式阻断、仅官方 HTTPS 拉取 `.sha256` 与 HTTPS-only 下载、`contrib/meson.build` 白名单过滤与还原、静态 LZ4 元数据与 cross-file 解析、5 项白名单 contrib 保留与非白名单剔除、默认强制静态 `liblz4`、RPATH/随包库/符号链接 fail-closed、Mach-O 缺 `minos`/`LC_LAZY_LOAD_DYLIB`/`LC_LOAD_UPWARD_DYLIB`/`@rpath` 校验、PE `.rsrc` `RT_MANIFEST` XML 与 Delay Import 校验以及截断二进制 fail-closed 的正反用例单元测试（29/29 通过） |
| `.github/workflows/pg-sidecar.yml` | 6 目标独立构建草稿 workflow（仅 `workflow_dispatch`，含脚本单测、静态 LZ4 + 5 contrib 编译裁剪、硬门禁扫描与 PE 架构检查、集群冒烟与工件上传） |

---

## 5. 后续 Phase 1+ 宿主与打包改造精确规格

> 以下规格基于对本仓当前代码的逐文件核对制定，供 Phase 1 正式接入时按清单落地，本次 Phase 0 不改动任何现有业务或发布文件。

### 5.1 Day-1 数据目录与状态布局（`backend/crates/stravia-core/src/data_paths.rs`）

在现有 `DataPaths`（`db/`、`state/`、`logs/`、`diagnostics/` 等）基础上规划独立 PostgreSQL 子树，禁止复用 `db/gateway.db` 路径：

```text
<data_dir>/
  .instance.lock              # 既有实例独占锁（PG 必须在持锁期间运行，停服后才释放）
  pg-state.json               # Day-1 集群状态清单：active_major(18), pg_version("18.7"),
                              # cluster_id, locale("builtin:C.UTF-8"), checksums(true),
                              # last_clean_shutdown_at, upgrade_staging(optional)
  pg-data/
    18/                       # 按主版本隔离 PGDATA，预留未来 18 -> 19 就地/pg_upgrade 升级
  logs/
    postgres.log              # 由 PgSidecarSupervisor 重定向并按日/大小轮转
```

- **Unix `AF_UNIX` Socket 路径策略（< 108 字节硬限制）**：
  - macOS/Linux 用户家目录或自定义中文 `--data-dir` 极易使 `<data_dir>/pg-run/.s.PGSQL.<port>` 超过 `sun_path` 的 104/108 字节上限。
  - **规则**：优先使用短路径运行时目录（Linux `$XDG_RUNTIME_DIR/stravia-pg-<hash8>` 回退 `/tmp/spg-<uid>-<hash8>`；macOS `/tmp/spg-<uid>-<hash8>` 或 `$TMPDIR` 校验长度 `< 80B`），权限严格 `0700`，并在启动前验证目录属主为当前 UID 且非符号链接（防 symlink 劫持）；`hash8` 取自规范化 `data_dir` 的 FNV-1a/SHA-256 前 8 位以支持多数据目录隔离。
- **Windows 连接策略**：
  - 绑定 `127.0.0.1` 动态空闲端口（`port=0` 预探或原子端口探测 + 重试）+ `scram-sha-256` 随机 32 字节一次性口令（写入 `0600`/当前用户 ACL 的临时 passfile 供 `initdb --pwfile` 后即刻删除，运行期仅留在内存连接串中，绝不落盘或打印日志）。

### 5.2 进程树与信号语义改造（`backend/apps/stravia-desktop/src/worker_sidecar/process_tree.rs`）

核对现有 `ManagedProcessTree`（`worker_sidecar/process_tree.rs:103-270`）后，发现**不可直接原样套用到 `postgres`**：

1. **Linux `PR_SET_PDEATHSIG` 信号必须改为 `SIGINT` 而非 `SIGKILL`**：
   - 现有 `process_tree.rs:124` 设置 `PR_SET_PDEATHSIG, SIGKILL`，适用于无状态/可强杀的 Worker，但若桌面壳崩溃，向 `postgres` 直接发 `SIGKILL` 会强制进入崩溃恢复；改为 `PR_SET_PDEATHSIG, SIGINT` 可让 postmaster 在父进程意外退出时立即执行 Fast Shutdown（实测 ~113 ms 干净落盘），且不影响兜底安全（即使极端场景未及处理，WAL + `full_page_writes=on` + `data_checksums=on` 仍保证 0 损坏恢复）。
2. **绝不使用 `SIGTERM` 停服**：
   - 本次实测再次验证：`SIGTERM` 触发 PG Smart Shutdown，只要池中仍有 1 条空闲连接就会无限期挂起。
   - `PgSidecarSupervisor` 停服阶梯必须固定为：
     1. 关闭上层 `PgPool`（`Gateway::shutdown()`）→
     2. Unix 向 postmaster 发 `SIGINT`（或调用 `pg_ctl -m fast stop`）；Windows 调用 `pg_ctl -m fast stop` → 等待最多 **10 秒** →
     3. 超时后发 `SIGQUIT`（Immediate Shutdown）等待 **3 秒** →
     4. 仍未退出才升级 `kill(-pgid, SIGKILL)` / `TerminateJobObject`（同时记录诊断告警）。
3. **移除 `ManagedProcessTree::Drop` 中的无条件 `SIGKILL`（针对 PG 专用句柄）**：
   - PG 进程树句柄须支持 `graceful_shutdown()` 显式异步停服；`Drop` 仅作为未调用停服时的最后兜底（且先尝试 `SIGINT`）。
4. **Windows `CREATE_NO_WINDOW`**：
   - Windows 拉起 `initdb.exe` / `postgres.exe` / `pg_ctl.exe` 时须附带 `CREATE_NO_WINDOW`（`0x08000000`），避免桌面端闪烁控制台黑框。

### 5.3 桌面启动与停服时序改造（`backend/apps/stravia-desktop/src/lib.rs`）

当前 `shutdown_desktop()`（`lib.rs:425-472`）的顺序为：
1. `Approvals::shutdown()`
2. `DesktopWorkerSupervisor::shutdown()`（5s 排空）
3. `DesktopGatewayRuntime::shutdown()` + `Gateway::request_shutdown()`
4. `NativeAdminSession::revoke()`
5. `Gateway::shutdown()`
6. `StartupController::mark_clean_shutdown()`
7. `InstanceLock::release()`

**Phase 1 接入 `PgSidecarSupervisor` 后的精确时序要求**：
- **启动阶段**（`initialize_desktop()`，`lib.rs:640` 附近）：
  - 在 `prepare_desktop_data()` 拿到 `InstanceLock` 之后、`GatewayBuilder::new(config)` 之前拉起 `PgSidecarSupervisor`：校验内嵌 `pg18/` 完整性 → 首次则 `initdb` 并原子写 `pg-state.json` → 启动 `postgres` 并探活至 `SELECT 1` → 将隔离 DSN 注入 `GatewayConfig`。
  - 若启动中途取消或失败，**`cleanup_partial_startup()`（`lib.rs:902-932`）必须同步调用 `pg_supervisor.shutdown().await`**（顺序在 `gateway.shutdown().await` 之后），防止留下孤儿 `postgres` 占用目录锁。
- **停服阶段**（`shutdown_desktop()`，`lib.rs:425-472`）：
  - `PgSidecarSupervisor::shutdown()` **必须严格排在第 5 步 `Gateway::shutdown()`（已彻底关闭 `PgPool`）之后、第 6 步 `mark_clean_shutdown()` 与第 7 步 `InstanceLock::release()` 之前**！
  - 原因：若在 `InstanceLock::release()` 之后才停 PG，macOS `app.request_restart()`（`open -n`）拉起的新实例会立刻读到未落盘的 `postmaster.pid` 并启动冲突。

### 5.4 Windows 产品更新接管改造（`backend/apps/stravia-desktop/src/product_update.rs`）

核对 `install_product_update()`（`product_update.rs:451-530`）与 `installer_exit_hook()`（`product_update.rs:344-354`）：
- 当前仅在 `#[cfg(windows)]` 下调用了 `DesktopWorkerSupervisor::pause_for_update().await`（`product_update.rs:463-466`）。
- **必须新增问题防线**：Windows NSIS 安装器会原地覆盖安装目录内的 `resources/pg18/bin/postgres.exe` 和 `libpq.dll`。只要 `postgres.exe` 仍在运行，Windows 文件锁会导致 NSIS 覆盖失败或要求重启电脑。
- **改造规格**：
  1. 在 Windows `install_product_update()` 进入 `install_update.install(&bytes)` 之前，按顺序先暂停 `DesktopWorkerSupervisor`，再调用 `PgSidecarSupervisor::pause_for_update()`（先将 HTTP 服务进入维护态/排空或断开 `PgPool`，然后执行 `pg_ctl -m fast stop` 彻底退出 `postgres.exe`，释放全部二进制与数据文件句柄）。
  2. 与 `DesktopWorkerSupervisor` 一样采用 RAII `PgUpdatePause` guard：如果用户取消 UAC 或 NSIS 启动失败，guard `Drop` 时自动恢复拉起 `postgres.exe` 并通知恢复；仅在 `installer_exit_hook` 真正触发（NSIS 成功接管后）保持停止并由新版本接续启动。
  3. macOS / Linux 更新路径（`product_update.rs:503-513`）已统一走 `crate::shutdown_desktop(&app, startup.inner()).await` → `app.request_restart()`，只要 5.3 节停服时序就位，macOS / Linux 更新即可自动先干净停库再重启。

### 5.5 macOS 交叉打包与签名改造（`.github/scripts/package_macos_cross.py`）

核对 `.github/scripts/package_macos_cross.py`（全文件 486 行）后，识别出 4 处必改点：
1. **新增 CLI 参数**：`--pg-sidecar-dir <path>`（指向对应架构 `macos-aarch64` / `macos-x86_64` 裁剪并通过 `check_native_licenses.py` 门禁的 `pg18/` 目录）。
2. **`assemble_app_bundle()` 嵌入与架构强校验**：
   - 将 `pg18/` 拷贝至 `Stravia.app/Contents/Resources/pg18/`（保留符号链接与可执行位）；
   - 对 `pg18/bin/postgres`、`pg18/lib/libpq.5.dylib` 以及 `pg18/lib/postgresql/` 下 5 项官方 contrib（`pg_stat_statements.dylib`、`btree_gin.dylib`、`btree_gist.dylib`、`pg_trgm.dylib`、`pg_prewarm.dylib`）调用现有 `verify_macho_architecture(..., expected_arch)`，防止 x86_64/arm64 混包！
3. **`sign_and_verify_app()` 嵌套签名顺序与 Entitlements 隔离**：
   - **关键点**：现有 `Entitlements.plist` 含 `com.apple.security.cs.allow-unsigned-executable-memory`（仅供主程序 Wasmtime），不应直接套给 `postgres`；而 macOS Hardened Runtime + Gatekeeper / Notarization 要求**所有内嵌 Mach-O（`lib/*.dylib`、`lib/postgresql/*.so`、`bin/*`）必须先于外层 `.app` 以 Hardened Runtime 签名**。
   - 改造顺序：
     1. 先逐一签 `Contents/Resources/pg18/lib/**/*.dylib` 和 `*.so`（`rcodesign sign --code-signature-flags runtime`）；
     2. 再逐一签 `Contents/Resources/pg18/bin/*`（`rcodesign sign --code-signature-flags runtime`，不含多余 JIT/unsigned-exec entitlement）；
     3. 最后签整个 `Stravia.app`（带主程序 `Entitlements.plist`）；
     4. 验证阶段增加对 `Contents/Resources/pg18/bin/postgres` 的 `rcodesign print-signature-info` 校验（确认 `RUNTIME` 标志存在）。
4. **Updater 归档与 DMG 体积**：
   - `create_updater_archive()`（`tar + pigz`）与 `create_dmg()`（`genisoimage` + `UDZO`）自动纳入 `Contents/Resources/pg18/`，预计增重 ~5.5–6.5 MiB（压缩后）。在 `create_updater_archive()` 校验清单中追加检查 `Contents/Resources/pg18/bin/postgres` 存在。

### 5.6 Linux AppImage 与 Windows NSIS 打包改造（`tauri.conf.json` / `release.yml` / `ee-desktop-release.yml`）

- **Tauri 资源声明**：通过 `bundle.resources` 将对应目标架构的 `pg18/` 打包至 Tauri `resource_dir()/pg18`（各平台落点：macOS `Contents/Resources/pg18`、Windows `<InstallDir>/pg18`、Linux AppImage `$APPDIR/usr/lib/Stravia/pg18` 或 `$APPDIR/usr/share/pg18`，运行期统一通过 `app.path().resource_dir()?.join("pg18")` 解析）。
- **Linux AppImage 特别注意点**：
  - `linuxdeploy` 默认会扫描二进制并尝试修补 RPATH / 拉取宿主机共享库；**必须避免 `linuxdeploy` 把 `pg18/bin/*` 当成顶层 AppRun 可执行文件重写其 `$ORIGIN/../lib` RPATH 或把宿主机 `libz`/`glibc` 混入**（放在 `bundle.resources` 非 `usr/bin` 目录即可避开 `linuxdeploy` 自动重写，但 Phase 1 仍需在生成 AppImage 后挂载解包并运行 `check_native_licenses.py` 复验）。
  - AppImage 运行时 `$APPDIR` 是只读 FUSE/SquashFS 挂载点，`PgSidecarSupervisor` 严禁向 `resource_dir()` 写任何文件（`PGDATA`、`pg-state.json`、`postgres.log`、`AF_UNIX` socket 全部位于用户可写目录）。
- **社区版 / 专业版共享 Sidecar 工件对接（`release.yml` & `ee-desktop-release.yml`）**：
  - 精简 PG 18 Sidecar 与业务代码完全解耦，建议作为独立版本化产物（按 `pg-<version>-<target>` 归档 + `.sha256` + `license-report.json`）发布至内部 Artifact Store / Release 资产并锁定 SHA-256；
  - 社区版（`release.yml`）与专业版（`ee-desktop-release.yml`）在桌面构建 job 中按目标架构拉取并验签同一份锁定 SHA-256 的 PG 18 Sidecar 工件，既不重复编译 PG 18（节省 ~3–5 分钟/平台），又保证社区版与专业版底层数据库运行时比特级一致。

---

## 6. Forgejo CI 6 平台交叉构建实证与待真机补齐项

### 6.1 Forgejo Linux 容器全 6 平台交叉构建实证（Run `#3696` / `index=454`，7/7 全绿）

`.github/workflows/pg-sidecar.yml` 已全量迁移至 Forgejo Linux 容器交叉编译（与 `ci.yml` / `release.yml` 复用同一套 `osxcross` + `clang-cl`/`xwin` 镜像，无需外部 macOS/Windows 付费 Runner），并于 commit `535b984ca8` 完成 7/7 Job 全绿验证（总耗时 ~5.5 分钟，前置 `unit-test-scripts` 单次拉取并 SHA-256 校验 PG `18.7` 与 LZ4 `1.10.0` 源码包共享至 6 个构建任务，内置 `mirrors.aliyun.com` 镜像回退）：

| 目标平台 | 容器与工具链 | 解压体积 | 归档体积 | 二进制数 | 门禁与实测结果 |
|---|---|---:|---:|---:|---|
| `linux-x86_64` | `ubuntu-latest` (`gcc` + Meson) | `17.14 MiB` | `5.66 MiB` (`.tar.zst`) / `4.95 MiB` (`.tar.xz`) | 31 | 4 依赖（`libc`/`libm`/`libpq`/`libz`），0 违规；非 root `pgsmoke` 完整集群冒烟通过（`C.UTF-8` + 5 contrib + LZ4 TOAST/WAL + `pg_checksums`） |
| `linux-aarch64` | `ubuntu-latest` (`aarch64-linux-gnu-gcc` + `qemu-aarch64-static`) | `20.66 MiB` | `5.86 MiB` (`.tar.zst`) / `4.89 MiB` (`.tar.xz`) | 31 | 5 依赖（`ld-linux-aarch64`/`libc`/`libm`/`libpq`/`libz`），0 违规；静态 `liblz4.a` 编入 |
| `macos-aarch64` | `stravia-ci:macos-cross` (`oa64-clang`, MacOSX 15.5 SDK) | `16.86 MiB` | `5.05 MiB` (`.tar.zst`) / `4.22 MiB` (`.tar.xz`) | 31 | Mach-O `arm64`、`minos <= 11.0`、`rcodesign` ad-hoc 签名、3 依赖（`libSystem.B`/`libz.1`/`@loader_path/../lib/libpq.5.dylib`），0 Homebrew/GPL 泄漏 |
| `macos-x86_64` | `stravia-ci:macos-cross` (`o64-clang`, MacOSX 15.5 SDK) | `16.39 MiB` | `5.40 MiB` (`.tar.zst`) / `4.79 MiB` (`.tar.xz`) | 31 | Mach-O `x86_64`、`minos <= 11.0`、`rcodesign` ad-hoc 签名、3 依赖，0 Homebrew/GPL 泄漏 |
| `windows-x86_64` | `stravia-ci:x64` (`clang-cl` + `lld-link` + `llvm-lib` + `llvm-rc` + `/usr/local/xwin`) | `14.91 MiB` | `6.23 MiB` (`.zip`) | 31 | PE `coff-x86-64`、UTF-8 + `longPathAware` Manifest 经 `rc` 资源编译内嵌、0 违规；Wine 下全部 7 个 `.exe` `--version` 与 `libpq.dll` 动态绑定冒烟通过 |
| `windows-aarch64` | `stravia-ci:x64` (`clang-cl` + `lld-link` + `llvm-lib` + `llvm-rc` + `/usr/local/xwin`) | `14.64 MiB` | `6.02 MiB` (`.zip`) | 31 | PE `coff-arm64`（严格门禁实证 `x64_libs == 0`）、UTF-8 + `longPathAware` Manifest 内嵌、静态 `liblz4.lib` 编入、0 违规 |

### 6.2 仍待真机 / Phase 1 补齐的运行期验证项

以下运行期验收无法由 Linux 容器完全替代，须作为 Phase 0 → Phase 1 桌面集成准入门禁在目标真机补齐：

1. **Linux aarch64**：在真机 ARM64（或 `qemu-aarch64-static` 完整用户态）补跑 `initdb` / `shared_preload_libraries=pg_stat_statements` / `lz4` / `pg_checksums` 集群冒烟。
2. **macOS arm64 & x86_64**：
   - `package_macos_cross.py` 嵌套 Hardened Runtime 签名后，在真实 Apple Silicon 与 Intel macOS（macOS 11+）验证 Gatekeeper 放行、`initdb`、`postgres` 启动与 5 项 contrib + LZ4 读写。
3. **Windows x86_64 & aarch64**：
   - 当前 `/usr/local/xwin` 仅含 MSVC CRT/SDK 头文件与 `.lib`，不含可再分发 `vcruntime140*.dll`；Phase 1 接入桌面端打包时须随包补齐官方 VC Redist（或切换静态 CRT 链接）并在未装全局 VC Redist 的干净 Windows ARM64 / x64 虚拟机验证零依赖启动；
   - 在真实 **Windows ARM64** 与 **Windows x64（简体中文 GBK/CP936 非 Beta UTF-8 系统代码页）** 真机/VM 上补跑 `initdb.exe` / `postgres.exe`（含中文与空格 `PGDATA` 路径，验证内嵌 UTF-8 Manifest 生效、5 项 contrib 与 LZ4 TOAST/WAL）；注：Wine 下 `initdb.exe` 因 Wine `find_my_exec`/`win32 error 127` 限制跳过集群初始化，仅完成 7 个 `.exe` 的 `--version` 加载冒烟；
   - Windows KVM 黄金镜像实测 `pg_ctl -m fast stop` + NSIS 覆盖升级（验证 `product_update.rs` 释放文件锁无 `EBUSY`），以及后续静态 zlib 对接使 Windows `pg_dump -Fc` 支持压缩。
