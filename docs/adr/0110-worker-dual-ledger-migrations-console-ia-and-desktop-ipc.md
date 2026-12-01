---
status: accepted
---

# Worker 双账本数据库演进、控制台信息架构与 Desktop IPC 边界

对齐 [ADR-0058](0058-own-connect-client-apply-in-desktop.md)、[0073-cutover-to-single-baseline-schema.md](0073-cutover-to-single-baseline-schema.md) 与 [ADR-0099](0099-centralized-mcp-management-and-http-bridge.md)。

将 `StraviaWorker` 纳入平台持久层、管理控制台与桌面端后，必须同步锁死四条高返工成本的跨层边界：开源 CE 与商业 EE 的数据库迁移物理隔离、SQLite 与 PostgreSQL 双后端对观测大表多态演进的性能一致性、控制台页面组织与扩展缝，以及 Desktop 宿主操作与局域网 HTTP 管理面之间的安全隔离。

## 决策

- **CE / EE 物理双账本与中性维护扩展缝**：
  - 延续 [ADR-0099](0099-centralized-mcp-management-and-http-bridge.md) 的物理隔离模式：通用 Worker 节点、凭据、一次性注册令牌、节点模型快照、规格缓存、许可确认、模型下载队列、`Worker Transfer Grant` 与 `audio_transcript_derivatives` 全部落入开源 CE `_sqlx_migrations`（零商业表或列）；商业版浏览器 Profile、域名抓取规则、API Key 浏览器策略、浏览器会话与接管授权全部隔离在独立 `_stravia_ee_migrations` 账本中，经外键关联 CE `workers(id)` / `api_keys(id)` 且绝不修改 CE 表结构。从 EE 降级回 CE 时启动不被 EE 账本阻断，`ee_browser_profiles.worker_id ON DELETE RESTRICT` 仍保守阻止误删含登录态 Profile 的节点。
  - CE 新增两个纯中性后端扩展缝：`WorkerDeleteGuard`（在删除节点事务中允许外部扩展补充引用校验，数据库 `RESTRICT` 作最终兜底）与 `MaintenanceSweepHook`（将外部短命状态回收与保留期清理统一挂入 Platform 的 5 分钟高频清扫与 1 小时保留期清扫双循环，避免分散定时器并按批次限额控制 SQLite 写锁）。
- **原地多态演进与双后端迁移性能策略**：
  - `model_backends` 与 `target_attempt_observations` 采用原地多态扩展（`backend_kind` + 可空 `provider_id` / `worker_id` + 互斥 `CHECK` 与局部索引），不拆平行表以保留单一主键、统一混排查询与外键保护；`audio_transcript_derivatives` 与 `worker_transfer_grants`（单表区分持久化 `artifact` 与请求级 `ephemeral_file`）独立建表，零破坏既有 `media_derivatives` 与 `artifacts`。
  - PostgreSQL 通过 `DROP NOT NULL`、`ADD COLUMN ... DEFAULT` 与 `NOT VALID` 约束实现毫秒级零表重写；SQLite 对需改可空性与约束的表纳入受控 12 步表重建通道（`PRAGMA foreign_keys = OFF` + 前后 `foreign_key_check`），换取双后端完全一致的 `NULL` 与 `CHECK` 语义（拒绝空串哨兵）。
  - `stats_usage_buckets` 与 `stats_usage_checkpoints` 以 O(1) 增量加列（不回填历史桶）并重建统计视图与触发器（新增 `scope = 'worker'`、结转物理计量列并修复 `avg_output_tps` 过滤条件）。全部结构迁移复用不定进度启动报告并同步刷新双端参考 Schema（对齐 [0073-cutover-to-single-baseline-schema.md](0073-cutover-to-single-baseline-schema.md)）。
- **控制台信息架构对标 `Providers`、单一 SSE 与 4 处中性 WebUI 缝**：
  - 侧栏 `Setup` 新增 `Workers`（`/workers` → `/workers/[id]?view=overview|models|routes|tasks`），与 `Model Services`（`/providers` → `/providers/[id]`）1:1 同构；本地模型的三态工作流（`已安装` | `发现与添加` | `下载队列`）原生收口于单节点上下文 `/workers/[id]?view=models`，消除跨节点下拉切换的割裂感。
  - CE 通过单一 `GET /api/v1/workers/events` SSE 通道承接节点状态、按需节流遥测、组件作业与模型下载进度；`/stats` 与 `/logs` 按需渐进呈现 Worker 维度与非 Token 物理计量，纯云端零 Worker 实例保持零冗余列。
  - CE `#webui-extensions` 仅开放 4 处纯中性扩展缝（`publicRoutes`、`worker-detail:tabs`、`web-search:fetch-extensions`、`api-key:tool-policies`），保证 CE 界面零灰色锁头与商业占位噪点；CE 单在线 Worker 上限提供可行动的停用切换引导，macOS 本机静默提示本地无 Iris 并引导混连远程节点。
- **Desktop Tauri IPC 与 HTTP `/api/v1/*` 零重叠安全边界**：
  - 严格对齐 [ADR-0058](0058-own-connect-client-apply-in-desktop.md)：在线 Worker 的全部业务与资产管理（节点状态、排空、组件 `Preflight Doctor`/安装/热切换、模型发现/下载/GC、路由挂载）100% 走平台 HTTP `/api/v1/workers/*`，本机 Sidecar 在线时与远程 Worker 共享同一套控制面与视图。
  - Desktop 专属 Tauri IPC Commands 严格收口为仅限主窗口调用的本机宿主与离线操作（本机 Sidecar 启停/重启、核心二进制升级与离线导入、OS 原生路径选择、`<runtime-root>` 搬迁、停用态分层磁盘清理与打开本地日志），绝不暴露到 HTTP 端点，防范桌面端开启局域网访问绑定 `0.0.0.0` 时被远程操纵本机进程或文件系统。
- **统一 `409 resource_in_use` 引用阻断契约与干净切口**：
  - 所有破坏性操作与外键引用保护（删除 Worker、卸载模型、更改或删除被绑 Route、删除商业 Profile）统一返回 `409 resource_in_use` 及结构化 `blockers[]` 清单供前端直接展示并跳转解绑，绝不泄露底层数据库外键原文。
  - 既有 `MediaGenerationConfig`、`RouteTarget` 与路由绑定 API 执行干净多态切换，不保留遗留兼容垫片。

## 备选方案与取舍

- **将本地模型目录设为独立全局页面并顶部下拉切换 Worker**：被否。模型适配度、已装引擎版本与已安装库存均强绑定单台节点硬件与版本，收口进 `/workers/[id]?view=models` 与 `/providers/[id]?view=models` 保持一致心智模型。
- **为规避 SQLite 表重建而使用空串哨兵，或将 Worker 目标/观测拆入平行表**：均被否。空串哨兵制造双后端语义分叉与隐蔽查询缺陷；平行表会令混排路由、冷却与统计聚合被迫维护双路查询。
- **经 HTTP `/api/v1/*` 暴露 Desktop 本机 Sidecar 启停与磁盘搬迁**：被否。桌面端允许开启局域网共享，宿主文件系统与进程生命周期控制必须严格锁在本地 Tauri IPC 边界内。

## 影响与约束

- Phase 1 先落盘 CE 双后端迁移、`/workers*` 控制台、单一 SSE、4 处 WebUI 扩展缝与统计/观测演进；Phase 2 由商业版通过独立账本与扩展缝零侵入挂载浏览器控制台与免登录接管端；Phase 3 在 Desktop 补齐专属 Tauri IPC，全程不产生跨阶段返工。
