---
status: accepted
---

# ADR-0121: 显式计费账本与异步汇总 Outbox（废止 ADR-0085）

本决策正式取代（Supersedes）[ADR-0085](0085-record-cost-and-billing-with-interaction-observation.md)，并配套 [ADR-0120](0120-unify-storage-on-postgresql-18-and-retire-sqlite.md) 的 PostgreSQL 18 Clean-Slate 基线：彻底废止在观测表上通过 25 个数据库触发器同步维护消费账本与 15 分钟汇总表的方案，改为应用层在计费结算路径**显式写入按月分区计费账本 `billing_entries`、按序行锁更新统一 `spend_ledgers`，并追加轻量 `stats_rollup_outbox`**，由后台异步 `StatsRollupWorker`（`FOR UPDATE SKIP LOCKED`）微批折叠至 `usage_rollups_15m` 与 `model_rollups_15m`。

## 背景

[ADR-0085](0085-record-cost-and-billing-with-interaction-observation.md) 曾以观测写入触发器同步更新消费与统计汇总，在双后端时期虽然集中了口径，但在高并发与长期演进中暴露出 4 类根本性缺陷：

1. **全局单点锁串行化**：25 个延迟约束触发器在 `target_attempt_observations` 写入链路内集中争用 `stats_usage_batch(id = 1)` 全局锁与 `stats_model_facts` 共享锁，并迫使代码设置 `plan_cache_mode = 'force_generic_plan'`，直接扼杀多连接并发写入。
2. **隐蔽的跨触发器状态机与视图负债**：依赖 `stats_usage_batch`、`stats_usage_batch_sources`、`stats_usage_checkpoints`（52 列影子表）、`stats_model_facts` 及 10 个统计视图维持增量一致性，排障与 Schema 演进极易产生隐式耦合。
3. **删除个人 Key 触发器补丁**：为避免删除个人 API Key 丢失操作员归属，额外维护 `deleted_personal_key_owners` 表、`personal_key_owners` 视图与 `retain_personal_key_owner` 触发器。
4. **生命周期耦合**：交互观测明细需要按日快速过期卸载，而计费事实与历史汇总需要长期留存且不可重算；两者绑在同一触发器链路中导致难以独立控制持久化等级（`synchronous_commit`）与保留周期。

## 决策

### 1. 应用层显式写入不可变计费账本与统一消费账本

- **新增按月分区 `billing_entries`（只追加计费明细）**：
  - 按 `PARTITION BY RANGE (charged_at)` 声明式月分区（0 `DEFAULT` 分区，由 `PartitionMaintainer` 滚动预建且 `retention_units = None` 禁止自动误删财务凭证）；
  - 使用 PG 18 原生 `id UUID DEFAULT uuidv7()` 与幂等唯一键 `(charged_at, attempt_id)` 防止重复入账；
  - 结算时直接快照开发者/后台操作员 `owner_user_id`（绝不混入外部终端用户），彻底退役 `deleted_personal_key_owners`、`personal_key_owners` 视图与 `retain_personal_key_owner` 触发器。
- **三表合一为统一 `spend_ledgers`（`WITH (fillfactor = 75)`）**：
  - 合并原 `api_key_spend`（`owner_kind = 1`）、`project_spend`（`owner_kind = 2`）与 `user_spend`（`owner_kind = 3`，仅限开发者/后台操作员）；
  - 放弃未隔离 `hashtextextended` 咨询锁，改为按 `(owner_kind, owner_id)` 固定偏序加行锁并采用 PG 18 原生 `MERGE INTO spend_ledgers ... RETURNING merge_action(), OLD.*, NEW.*` 在单次往返内完成滚动重置判断与原子扣费，消除死锁与双往返延迟。

### 2. 轻量 `stats_rollup_outbox` + 异步 `StatsRollupWorker`

- 废止全部 25 个统计触发器、10 个统计视图及 `stats_usage_batch` / `stats_usage_batch_sources` / `stats_usage_checkpoints` / `stats_model_facts` 4 张补丁表。
- 计费结算或观测完成时向轻量 `stats_rollup_outbox`（带 `commit_xid XID8` 与 `payload JSONB`）批量追加增量事件。
- 后台 `StatsRollupWorker` 使用 `FOR UPDATE SKIP LOCKED` 无锁竞争拉取微批（256–1,024 条），经 `INSERT ... SELECT * FROM UNNEST(...)` 与 `MERGE INTO` 幂等折叠至：
  - `usage_rollups_15m`（替代 `stats_usage_buckets`，保留全部 45+ 统计列，直接快照 `owner_user_id`，新增 PG 18 `total_tokens VIRTUAL` 派生列，`WITH (fillfactor = 75)`）；
  - `model_rollups_15m`（替代 `stats_model_breakdown_archive` 与实时/归档视图，`WITH (fillfactor = 75)`）。

### 3. `synchronous_commit` 分级写入与 `[RESERVED]` 商业化预留边界

- **强持久与低延迟分离**：
  - **Tier A（强制 `synchronous_commit = on`）**：`billing_entries`、`spend_ledgers` 及未来专业版钱包表严禁降级，确保已确认计费与限额扣减零丢失；
  - **Tier B（事务内 `SET LOCAL synchronous_commit = off`）**：观测明细、`stats_rollup_outbox`、`usage_rollups_15m` 与 `model_rollups_15m` 批写允许异步提交，大幅降低高频推理尾延迟。
- **`[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 租户、外部用户与专业版钱包边界**：
  - 在 `billing_entries` 与 `usage_rollups_15m` 预留 `tenant_id DEFAULT 'default'`、`end_user_id`、`billing_scope_kind (1=project, 2=pool)`、`billing_scope_id`（配对 CHECK 与零开销局部索引 `WHERE end_user_id IS NOT NULL`）；
  - 在 `spend_ledgers` 泛化预留 `owner_kind IN (4=end_user_in_project, 5=end_user_in_pool)`；**硬规约**：外部终端用户严禁写入无项目/无池边界的全局裸 `owner_kind = 3`；
  - 社区版聚焦配额限额与消费记账，真充值钱包（`ee_wallets`、`ee_wallet_grants` FEFO 赠送金、`ee_wallet_holds`、`ee_wallet_ledger` 按月分区流水、`ee_wallet_idempotency`、`ee_payment_orders`）归属专业版 `[RESERVED]`，未来经社区版零 `sqlx` 中性 `BillingReservationHook` 预留接入，Phase 1 保持零运行期写入、零 UI 与零支付回调。

### 4. 不可重算历史账本的无损迁移红线

`api_key_spend`、`project_spend`、`user_spend`、`stats_usage_buckets`、`stats_model_breakdown_archive`（合并旧库未折算 `stats_model_facts`）与 `instance_window_counts` 包含无法从已过期观测明细重算的累计事实。`stravia-tools migrate-v2` 与 `verify-v2` 强制原样无损搬运并核对每表行数、全部金额/Token 聚合和与规范化逐行 SHA-256，校验任一不匹配即中止切流。

## 权衡与风险

- **统计汇总秒级最终一致**：将 15 分钟汇总从同步触发器改为 `StatsRollupWorker` 异步消费后，管理端统计看板存在毫秒至秒级延迟（计费账本 `billing_entries` 与消费硬限 `spend_ledgers` 仍为强一致实时更新）。在停机路径中显式排空 Outbox 并靠幂等键兜底重放，平衡吞吐与准确性。
- **应用层纪律替代数据库触发器**：取消触发器后，所有产生计费的写入路径必须经统一应用层服务写入 `billing_entries` + `spend_ledgers` + `stats_rollup_outbox`，通过存储层封装与集成对账测试守卫不遗漏。

## 当前实测证据与未验证项

- **已实测通过**：PostgreSQL `18.7` 上 `billing_entries`（按月分区 + `uuidv7()` + 倾斜列 `SET STATISTICS 1000`）、`spend_ledgers`（`MERGE INTO ... RETURNING merge_action(), OLD.*, NEW.*`）、`usage_rollups_15m`（`total_tokens VIRTUAL`）、`model_rollups_15m` 与 `stats_rollup_outbox` 建表与 DML 实测通过；`PartitionMaintainer` 已实测保障 `retention_units = None` 的 `billing_entries` 永不被自动卸载。
- **待后续 PR 闭环验证**：`PR-2.2` 的 `StatsRollupWorker` 并发微批折叠、高并发计费幂等性压测、`AttemptUsageBatcher`（100ms/256 条）停机排空，以及 `PR-4.1` `migrate-v2` / `verify-v2` 对 6 张不可重算表的端到端对账验证。
