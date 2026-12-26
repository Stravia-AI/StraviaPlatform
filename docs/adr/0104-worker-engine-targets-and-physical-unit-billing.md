---
status: accepted
---

# 平台自管算力节点作为一等路由目标与非 Token 物理单位计费

补充限定 [ADR-0070](0070-run-all-model-vendors-as-wasm-plugins.md)；对齐 [ADR-0034](0034-layer-route-target-selection.md)、[ADR-0085](0085-record-cost-and-billing-with-interaction-observation.md) 与 [ADR-0086](0086-freeze-dual-currency-amounts-and-derive-history-from-first-rate.md)。

[ADR-0070](0070-run-all-model-vendors-as-wasm-plugins.md) 确立了所有模型 Vendor 统一走 Wasm 插件的原则，避免外部云端上游分裂出内置原生与外部 Wasm 两套执行语义。引入 `StraviaWorker` 本地算力引擎后，必须明确平台自管节点与外部云端 `Provider` 的主权分界、混排排队所有权、新增音频路由用途以及非 Token 物理计量与计费口径。

## 决策

- **二元执行主权边界（补充限定 ADR-0070）**：
  - 外部第三方云端上游（`Provider`）继续 100% 遵守 [ADR-0070](0070-run-all-model-vendors-as-wasm-plugins.md) 与 [ADR-0101](0101-host-native-vendor-codec-and-platform-interfaces.md) 的 Wasm Component 通道，绝不为云端上游开设原生特例；未来云端 TTS/STT Provider 通过新增独立可选 WIT 音频接口演进，不破坏存量 `1.0` 插件。
  - 平台自管算力节点（`StraviaWorker`）属于受管执行后端而非外部 Vendor，不伪装成 `Provider` 也不包进 Wasm 插件，而是经 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) 原生 `/worker/v1/*` 控制面、独立二进制流与 Transfer Grant 接入，避免大音频文件与流式分块穿越 Wasm 线性内存。
- **显式单节点 `TargetDestination::WorkerEngine` 与只读 `WorkerModel`**：
  - 路由目标扩展为多态 `TargetDestination::Model { provider_id, model_id } | WorkerEngine { worker_id, engine_id, model_id }`，两类 Target 在同一 `Route` 的优先级泳道内平等混排（例如高优先级本机 GPU + 低优先级云端弹性兜底）。
  - 不引入按 `tags` 动态匹配多台 Worker 的虚拟选择器 Target，严格保持「1 条 Target = 1 份独立健康冷却状态 + 1 个观测目的地 + 1 条外键引用保护」；多台同模型节点的池化通过在同优先级泳道挂载多条 Target 实现。
  - `WorkerModel` 作为节点本地安装事实的只读快照，不复制 [ADR-0084](0084-pin-provider-model-fields-individually.md) 的逐字段 Pinning，仅支持平台侧 `auto` / `force_disabled` 选择策略（严禁 `force_enabled` 绕过本地未安装或架构不支持的物理事实）与运营默认参数覆写；模型卸载后标 `unavailable` 保留既有 Target 标示漂移；只要仍有任意启用或禁用 Target 引用某 `Worker`，一律拒绝删除该节点。
- **Platform 统一有界等待队列与 Worker 非阻塞 `slot_busy`**：
  - 选路遵循 [ADR-0034](0034-layer-route-target-selection.md) 的分层资格过滤，非对话路由不构造对话续接、会话亲和或前缀缓存亲和。
  - **有备即快切、无备才排队**：高优先级 Worker 满槽而同 Route 存在其他空闲合格 Target 时默认直接快切备用 Target；仅当整条 Route 无任何空闲合格 Target 或管理员为目标显式配置 `max_queue_wait_ms > 0` 时，请求才进入 **Platform 统一持有的有界等待队列**（Worker 引擎侧保持非阻塞，满槽即返 `slot_busy`），由 Platform 监听 `CapacityUpdate` 唤醒并重选任一可用目标，防止请求死锁在单台慢节点上。
  - 容量/状态拒绝（`slot_busy` / `queue_timeout` / `worker_draining` / `model_unavailable`）触发快切且**绝不计入重试预算或故障冷却**；引擎崩溃、OOM 等执行故障才计入冷却。同泳道均空闲平手时软偏好已将该模型常驻显存（`loaded_models`）的节点，但绝不压过显式优先级或阻断满槽快切。
  - 非推理用途的流量均衡改按近 1 小时成功请求数（音频用途可按时长加权）、延迟偏好改按成功率与端到端/首块延迟；流式音频写出首个分块或 SSE 事件即触发 `Client Output Commit`，此后禁止切目标。`Destination RPM` 扩展至 Worker 维度，默认不设 RPM 上限而主由物理能力槽位约束。
- **互斥单一 `RoutePurpose` 与列表可见性**：
  - 在 `inference`、`image_generation`、`web_search`、`audio_speech`、`audio_transcription` 之外增加 `embedding` 与 `rerank`。`GET /v1/models` 展示获授权的公开路由及用途，排除内部 `web_search`；编程客户端专用模型列表严格只返回 `inference`。
  - 文本检索只允许显式的 Worker 引擎目标。首次绑定冻结权重、分词、输入处理、池化、维度及归一化或打分语义；模型更新后不兼容的副本不得继续派发。更换向量空间时新建路由并重建索引，不以维度相同为依据快切。
  - `POST /v1/embeddings` 接受单条或成批原文，查询指令由调用者显式提供；每条返回原始索引及原生维度的 L2 归一化浮点向量。`POST /v1/rerank` 返回候选原始索引、相关性分数及分数类型（`logit` 为原始分数，`yes_probability` 为正类概率），先按分数降序、同分按索引升序，再截取 `top_n`。两种请求都不静默截断或返回部分成功，计量按实际输入词元而非向量元素或候选数。
- **一等后端载体区分、物理单位计量与统一 Route 计费**：
  - 观测尝试表与事件一等区分 `backend_kind ('provider' | 'worker')`（拒绝用 `provider_id` 伪装 Worker），统计桶新增与 `provider` 并列的 `scope = 'worker'`。
  - 增量扩展可选整数物理计量 `image_count`、`input_characters` 与 `audio_duration_ms`（云端或 Worker 缺失时由 Platform 按确定性规则补齐）；同时收紧 `avg_output_tps` 仅统计 `inference` 文本输出尝试，防止非推理流量污染吞吐率指标。
  - Worker 估算成本默认 `CostBasis::Untracked`（不伪报 `$0.00` 也不计作未知成本拉低覆盖率，允许管理员按需配置内部折算成本）；Route `BillingConfig` 在 `PerCall` / `PerToken` 之外扩展 `PerImage`、`PerMillionCharacters` 与 `PerAudioMinute`，严格遵守 [ADR-0085](0085-record-cost-and-billing-with-interaction-observation.md) 与 [ADR-0086](0086-freeze-dual-currency-amounts-and-derive-history-from-first-rate.md) 在观测事务内原子记账并冻结双币种纳单位，确保混排 Route 无论命中本地 Worker 还是云端 Provider 计费口径一致。

## 备选方案与取舍

- **把 Worker 包装为 Wasm Vendor 插件**：被否。Wasm 沙箱无法直接管理跨设备显存槽位与独立二进制音视频流，且迫使大音频文件反复拷贝进出 Wasm 线性内存。
- **支持按标签动态选节点的虚拟 Target 并在 Worker 本地排队**：被否。单个虚拟 Target 无法精确归因故障冷却与引用保护，且把队列下沉单台 Worker 会导致请求错过同路由其他空闲节点或云端备份。
- **复用 `provider_id` 存放 `worker_id` 并在 Route 计费上对本地 Worker 特判免计费**：被否。混淆 `Provider` 与 `Worker` 领域语义并破坏混排 Route 对 API Key `Spend Limit` 的一致计费契约。

## 影响与约束

- `model_backends`、`target_attempt_observations` 与 `stats_usage_*` 需同步支持 `backend_kind` 多态与物理计量列（迁移策略见 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md)）。
- 混排 Route 若仍误配 `PerToken` 而命中的本地 Worker 未上报 Token，沿用既有规则记为计费未知并在管理面提示，绝不伪造零金额。
