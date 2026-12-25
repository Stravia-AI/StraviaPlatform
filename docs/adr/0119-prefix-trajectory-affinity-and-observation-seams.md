---
status: accepted
---

# ADR-0119: 保持四域分离并沿四条接缝收口前缀、轨迹、路由亲和与观测架构

本决策部分修订 [ADR-0023](0023-prefer-targets-by-canonical-cache-prefix.md) 与 [ADR-0063](0063-record-four-direction-wire-debug-at-transport-boundaries.md)，并延续 [ADR-0006](0006-own-protocol-conversion-behind-canonical-stages.md)、[ADR-0034](0034-layer-route-target-selection.md)、[ADR-0060](0060-own-interaction-observation-outside-generation-chain.md) 与 [ADR-0112](0112-always-on-flight-recorder-and-platform-diagnostics.md) 确立的边界：不将 IR/协议转换、前缀与谱系（GenerationChain）、路由与缓存亲和（Router）及可观测性（Observation/FlightRecorder）合并为单一引擎，而是保持四域分离，沿四条已由多消费者验证的真实接缝实施深模块收口（方案 B）。

## 背景与四条既定口径核查摘要

基于当前仓库源码实证（基线 `d1b66197812963ac4ecc60b68e4419ad0fb184e4`；对应原观测修复提交为 `origin/dev` 上的 `b81c6eb59`，不含已排除的 SurrealDB 技能提交），对前缀、路由亲和、推理回放与跨连接切换四条既定规则及观测链路核查如下：

| 既定口径 | 核查结论 | 关键事实与已证实问题 |
| --- | --- | --- |
| **1. CacheAffinity**：30 分钟 TTL，写入门槛 ≥ 2 轮 | 主阈值一致，外围存在 3 处结构缺陷 | `router/cache_affinity.rs` 已落实 `1_800s` TTL 与 `has_follow_up` 门槛（写刷新整桶、读不续期）；但：① `CacheAffinity::new` 使用随机 `Uuid::new_v4()` 命名空间，导致跨实例/重启无法共享键（注：`runtime_cache/redis.rs` 中 `RedisCache::new` 外层仍使用进程级随机命名空间 `stravia:runtime:v1:<uuid>`，Phase 0 仅先消除 `CacheAffinity` 自身的内层随机 UUID 避免双层随机，跨进程/重启共享 Redis 仍需后续单独评估 `RedisCache` 外层命名空间策略）；② `GenerationChain` 回填 `previous_response_id` 后落入 `ConversationIdentity::GenerationParent`，短路 `allows_cache_affinity()`；③ 承接上述请求的 `RoutePolicyStateInner.conversation_targets`（`router/selector.rs`）为无界内存 `HashMap`，无 TTL 与淘汰上限。 |
| **2. 对话内 `system`/`developer`**：原序保留、不支持目标原位降级 `<system-reminder>` `user`、小白名单 | 高度一致 | 由 `stravia-protocol-contract::protocol::ir::instructions`（`INLINE_BOUNDARY` / `apply_instruction_capability`）单一事实源承载；仅 `custom` provider 在 `stravia-vendor-base` 保留显式 `options.mid_conversation_system = "native"` 开关。 |
| **3. 跨厂商推理与签名**：放弃乐观重放；受保护密文/签名仅原签发域回放，跨域剥离并保留明文/公开摘要 | 行为一致，存在依赖倒挂 | 已清除 ADR-0080 乐观重放，仅 `ThinkingProvenance::Own` 保留受保护块，`Foreign` 与 `Unknown` 均剥离并保留可读文本/摘要；但安全裁决原语 `history_marker`（`ThinkingSource`/`ThinkingProvenance`）位于 `stravia-observation` crate，导致核心热路径依赖观测 crate 内的安全裁决原语，破坏了观测层仅单向消费核心事实的边界（ADR-0060）。 |
| **4. 跨厂商/跨账号切换及切回（A → B → A）**：保留历史，按「带历史首次启动」重置执行轨迹与会话元数据 | 存在严重行为漂移（P0） | 宿主虽基于 `ModelTurnCursor.effective_provider` 注入 `model_turn_provider_changed`，但 10+ 个 vendor 插件中仅 `stravia-vendor-antigravity` 消费该字段；其余会话型插件直接由静态 `client_conversation_id` 或 `transport_affinity` 派生上游会话 ID；A → B → A 切回时宿主派生的 `session_affinity`、`transport_affinity` 与 `VendorWebSocketPool` 分区均不含轨迹世代，退回 A 切换前旧值；此外 `Fallback` 插件在持有 `atomic_lease` 时走 `defer_model_turn` 分支，跳过了 `model_turn_provider_changed` 注入。 |

同时，观测与热路径盘点暴露两类跨层痛点：

- **压缩请求体绕过录制去重与脱敏**：`VendorNetwork::http_start`（`plugin/network.rs`）在 `http::encode`（gzip/deflate/br/zstd）压缩之后才将字节传给 `request_observer` / `FlightRecorder`，使压缩体被标为 `base64`，绕过 `$stravia_content_ref`/`$stravia_cas_ref` 去重与 OAuth 字段级 JSON 脱敏。
- **重复哈希与前缀分叉诊断盲区**：单次多轮推理在 `GenerationChain`、`CacheAffinity`、`VendorRejectionCache`、`history_tail`、部分插件及 `FlightRecorder` 之间重复遍历哈希 5–7 次，且全栈缺少结构化的前缀分叉与缓存失效归因检查点。

## 决策：不合并为单一模块，采纳方案 B（四域分离 + 四条真实接缝收口）

### 为何不合并为单一模块

四个领域沿四条正交变化轴演进，强行合并为一个大一统引擎（方案 C）会破坏 ADR-0060 隔离边界并放大故障半径：

1. **IR 与协议转换（`stravia-protocol-contract` / `stravia-protocol-codec`）**：随上游协议与模态演化，保持纯函数、确定性与 WASM/宿主共用轻量边界。
2. **前缀与谱系（`GenerationChain`）**：承载权威历史 DAG、压缩窗口、准入与 SQL/CAS 事务栅栏。
3. **路由与缓存亲和（`Router`）**：承载多目标调度、冷却与软偏好，语义是 fail-open、短 TTL、可丢弃。
4. **可观测性与黑匣子（`Observation` / `FlightRecorder`）**：承载异步诊断、脱敏、CAS 压缩与 Bundle 导出，须允许背压丢弃且绝不阻塞主链（ADR-0060）。

同时否决纯局部修补（方案 A）：仅给各处打点补丁无法根治跨厂商切回（每新增插件仍可能漏判）、也无法消除多处重复哈希与口径漂移。

### 四条深模块接缝设计

1. **共享不可变前缀视图 `CanonicalPrefixView`**
   - 落位于 `stravia-runtime-contract::protocol::ir::prefix`，每请求按需懒计算一次（`controls_hash`、`history_controls_hash`、`leading_control_items/units`、`item_hashes` 与 `unit_offsets`），Request Hook 改写 `AiRequest` 时按需失效重算。
   - 由 `GenerationChain`、`RouteAffinityStore`、`VendorRejectionCache` 与 `Observation` 复用，消除热路径重复哈希与口径漂移；媒体块继续沿用摘要/资产引用，不对展开后的 Base64 做重复哈希。

2. **宿主拥有的执行轨迹 `ExecutionTrajectory(trajectory_epoch)`**
   - 在 `ModelTurnCursor` JSON 中以向后兼容方式新增 `#[serde(default)] trajectory_epoch: u64`，每次 `EffectiveProvider` 生效变化（含 A → B 与 B → A）单调递增，复用既有 SQLite/PostgreSQL 原子 CAS 与 `AtomicLease` 机制，不新增持久化表。
   - 宿主统一派生 `ExecutionTrajectory`，将 `trajectory_epoch` 混入 `session_affinity`、`transport_affinity`、`websocket_affinity` 并提供轮换后的 `execution_session_id`，自动隔离 `VendorWebSocketPool` 与插件会话；保持既有 `operation_metadata` 键名向后兼容，避免要求所有插件重复手写重置状态机。
   - **插件原生格式硬约束**：各插件原有会话、线程、对话与项目 ID 派生均与官方客户端规范严格对齐（如 SIWC 的 UUIDv5、Codex 的 UUIDv7、ClaudeCode/Command-Code 的 `native_session_id`、Kiro 的 `sess_` 与 `UUIDv5`、Grok 的 `UUIDv5`、OpenCode Free 与 Antigravity Ultra 的 `encode_id` / `project_id_for_uuid`）；宿主 `execution_session_id` 仅作 `trajectory_epoch >= 1`（或主亲和键缺省兜底）时的轮换种子，禁止任何插件绕过自身原生映射直接输出宿主裸 UUIDv4，也不得改变 `trajectory_epoch == 0` 的既有派生结果。

3. **统一有界路由亲和存储 `RouteAffinityStore`**
   - 合并 `RoutePolicyStateInner.conversation_targets` 与 `CacheAffinity`，统一托管于 `RuntimeCache` 的 `"affinity"` 域（TTL `1_800s`，复用现有有界容量淘汰与 fail-open 超时保护，不自研独立 LRU 状态机）。
   - 移除随机 `Uuid::new_v4()` 键命名空间，改用带版本的确定性键前缀（如 `v2:affinity` / `v2:conversation_affinity`），键中完整包含 `principal`、`route_id` 及对应隔离维度（`controls_hash` 或 `ConversationIdentity`），并复用 `CanonicalPrefixView` 输入。

4. **推理来源域归位 + 压缩前 Wire 录制 + `PrefixDiagnostics` 检查点**
   - 将 `history_marker` 的 `ThinkingSource` / `ThinkingProvenance` 裁决原语从 `stravia-observation` 迁回运行时协议/核心层，消除核心热路径对观测 crate 内安全裁决原语（`history_marker`）的依赖，恢复观测层仅单向消费核心事实的边界；并将 `model_turn/live.rs` 的出站准备时序收口为不可错序的 `AttemptRequestPreparer`。
   - `VendorNetwork::http_start` 在 `http::encode` 压缩之前向 `request_observer` / `FlightRecorder` 提供未压缩请求体视图，同时保留实际出站 `Content-Encoding` 与 `Content-Length` 头；当同时启用 `inline_media` 延迟展开与请求体压缩时，优先在展开前抓取紧凑占位符体，避免堆上同时驻留未展开体、展开明文体与压缩体三份大缓冲。
   - 在 `FlightRecorder` 新增 `DecisionCheckpoint::PrefixDiagnostics`，零额外哈希复用热路径摘要，严格区分 **Layer 1（IR 规范前缀匹配/分叉位置）** 与 **Layer 2（Egress 实际 Wire 变化与剥签/降级/续接裁剪计数）**，与 `cache_read_tokens` 并排定位缓存失效根因。

## CE / EE 边界兼容约束

基于对 `StraviaPlatformEE` 耦合面的只读核查，所有阶段演进必须遵守以下硬约束：

1. **前缀与亲和模块零 EE 生产耦合**：EE 对 CE 的前缀匹配、缓存亲和与会话亲和无直接生产引用，CE 内部重构 `RouteAffinityStore` 与 `CanonicalPrefixView` 不破坏 EE 编译契约。
2. **IR 公共枚举向后兼容**：EE 多个 crate（`stravia-ee-browser`、`stravia-ee-mcp`、`stravia-ee-js` 及集成测试）直接依赖 `stravia_runtime_contract::protocol::ir::{AiRequest, ContentBlock, MediaSource}`，严禁破坏性修改其公开变体与既有字段签名。
3. **保稳观测事务缝 `AttemptUsageSink`**：`stravia-ee-membership` 与 `stravia-ee-server` 通过 `stravia_core::interaction_observation::{AttemptUsage, AttemptUsageSink, AttemptUsageTx}` 挂载商业版隐私用量同步事务钩子；迁移或重构观测内部模块时必须保持 `stravia-core` re-export 路径、字段与事务签名稳定。
4. **保稳 `stravia-ee-import` 观测/统计持久化契约与管理端观测 API**：`interaction_observations`、`inference_run_observations`、`model_turn_observations`、`target_attempt_observations`、`observation_sequence`（仅 SQLite 为表，PostgreSQL 对应 `SEQUENCE public.observation_event_sequence`）、`stats_usage_buckets`、`stats_model_facts`、`stats_model_breakdown_archive` 的名称与精确列/序列契约（含 `cache_read_tokens`、`cache_write_tokens`）由 `stravia-ee-import` 双向严格校验；`/api/v1/observations/*` 与 `debug-bundle-tickets` 响应结构由 EE 集成与 E2E 测试守卫。任何涉及上述结构的 Schema 变更须与 EE 同步协调，本 ADR 的 Phase 0–3 均以零破坏性 Schema 变更为默认约束。
5. **插件 ABI 与 Hook 兼容**：保持既有 `operation_metadata` 字符串键名兼容历史已编译 WASM 插件；`HookRuntime` 改写 `AiRequest` 后触发 `CanonicalPrefixView` 失效重算。

## 演进路线、验收门禁与回滚点

| 阶段 | 核心交付 | 验收门禁 | 回滚点 |
| --- | --- | --- | --- |
| **Phase 0（止血修补，零 Schema 变更）** | ① `conversation_targets` 迁入 `RuntimeCache`（TTL `1_800s`）并移除 `CacheAffinity` 随机 UUID 命名空间；② `VendorNetwork::http_start` 在 `http::encode` 压缩前向 `FlightRecorder` 交付未压缩视图（兼顾 `inline_media` 内存约束）；③ 修补 `Fallback` 插件在 `atomic_lease` 下的 `model_turn_provider_changed` 只读注入而不破坏延迟批提交原子性。 | `router::cache_affinity`、`router::selector`、`router::selection`、`plugin::network`、`flight_recorder`、`plugin::execution` 单元测试与新增回归测试全绿；`cargo clippy` 零新增告警。 | 独立局部 commit，无持久化 Schema 或协议格式变更，可直接 `git revert`。 |
| **Phase 1（根治切换与切回）** | ① `ModelTurnCursor` 增补向后兼容 `#[serde(default)] trajectory_epoch: u64`；② 宿主构造 `ExecutionTrajectory` 并将 `trajectory_epoch` 混入 `session_affinity`/`transport_affinity`/`websocket_affinity` 及 `execution_session_id`；③ 会话型插件切换至 `execution_session_id` 并补齐 A → B → A 全插件契约测试。 | SQLite + PostgreSQL 游标序列化向后兼容测试、WebSocket 池切换隔离测试与多插件 A → B → A 回归测试通过。 | `trajectory_epoch` 使用 `#[serde(default)]`，回滚后旧版本忽略未知 JSON 字段平滑降级。 |
| **Phase 2（单次哈希与依赖方向修正）** | ① 引入 `CanonicalPrefixView` 贯通 `GenerationChain`、`RouteAffinityStore`、`VendorRejectionCache`；② 将 `history_marker` 迁出 `stravia-observation`；③ 封装 `AttemptRequestPreparer` 固化出站准备顺序。 | `stravia-core` 不再依赖观测侧安全裁决模块；Hook 改写后前缀视图失效测试、协议转换与边界映射全量回归通过；基准对比确认热路径重复哈希次数下降。 | 各接缝按独立 PR/commit 拆分交付，旧调用方逐一迁完后移除兼容入口。 |
| **Phase 3（结构化前缀与缓存诊断闭环）** | ① 新增 `DecisionCheckpoint::PrefixDiagnostics`（零新增热路径哈希）；② 扩展 Debug Bundle 与 WebUI 观测详情页并排展示 `cache_read_tokens`、IR 分叉点、亲和命中与剥签/切换计数。 | FlightRecorder v2 帧读写与 Bundle 导出回归测试、WebUI 单测与浏览器 E2E 通过，确认不改动上述 `stravia-ee-import` 观测/统计持久化契约。 | 新 Checkpoint 变体仅增量追加，前端对旧 Trace 无此检查点时静默降级隐藏面板。 |

## 权衡与风险

- **IR 前缀命中不等于上游必然缓存命中**：插件出口改写（如动态时间戳、私有会话过期或工具重排）仍可能令上游缓存失效；因此 Phase 3 必须将 Layer 1（IR 规范前缀）与 Layer 2（Egress Wire 变更）分开呈现，而非伪装为缓存命中保证。
- **Redis 外层命名空间现状**：`RedisCache::new`（`runtime_cache/redis.rs`）当前仍使用进程级随机命名空间 `stravia:runtime:v1:<uuid>`；Phase 0 仅移除了 `CacheAffinity` 自身的随机 UUID 命名空间（消除双层随机），使同一 `RuntimeCache` 实例下多 `CacheAffinity` 实例可确定性共享桶键。真正实现跨实例/跨重启 Redis 共享需要后续单独评估 `RedisCache` 外层命名空间及关闭清理策略（不在 Phase 0 改动 `RedisCache::new`）。
- **大载荷内存权衡**：启用 `inline_media` 且开启请求压缩时，录制压缩前未展开占位符体可避免在堆上并发驻留三份多 MB 缓冲，代价是压缩请求在调试包中以占位符呈现内联媒体（普通未压缩路径与文本/脱敏字段不受影响）。

## 当前未验证项

以下事项在制定本决策时尚未完成实测，须在对应阶段落地或联调时补齐：

1. **运行时 CPU / 内存基准与长上下文压测**：单请求 5–7 次重复哈希的真实延迟占比（ms）与 `conversation_targets` 在高流量下的内存增长斜率需在 100k+ token 长对话压测下以 profiler 量化。
2. **EE `ce` gitlink 差异与联合编译验证**：调研阶段 `StraviaPlatformEE/ce` 子模块未初始化，未比对 EE 锁定 commit 与当前 CE HEAD 的增量差异，也未在 EE 仓库执行联合 `cargo check` / `cargo test`。
3. **真实上游端点缓存命中联调**：OpenAI Responses、Anthropic Messages、Gemini、Codex、ClaudeCode、Kiro、Grok、Antigravity 等真实上游对 `prompt_cache_key`、会话头、轨迹轮换与压缩请求体的服务端缓存命中与会话重置行为未经实时联调验证。
