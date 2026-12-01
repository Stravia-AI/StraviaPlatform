---
status: accepted
---

# StraviaWorker 跨仓边界、零 AGPL 隔离与离线验签授权

将本地算力引擎（首期 `audio.cpp` TTS/STT）与商业版受管浏览器运行时（`StraviaIris`）统一纳入平台受管执行节点（`Worker`）体系时，需要在开源社区版（CE，`AGPL-3.0-only`）与商业版（EE）共享同一份闭源 `stravia-worker` 二进制的前提下，守住许可证隔离红线、收敛仓库拓扑并防止自托管环境绕过商业授权。

## 决策

- **双核心产品仓拓扑与双 Cargo Workspace 隔离**：不再维护独立的 `StraviaWorker` 或外部 `StraviaIris` 仓库，将闭源 `StraviaWorker` 与原 `StraviaIris` 统一收拢进闭源 Monorepo `StraviaPlatformEE`；整体产品体系收敛为开源 `StraviaPlatform`（CE）+ 闭源 `StraviaPlatformEE` + 独立无状态分发加速服务 `StraviaUpdater`。利用纯 Rust 控制层与原生 C++ CEF 构建门槛天然解耦的事实，`StraviaPlatformEE` 采用「根纯 Rust Workspace + 隔离 `iris/` 原生 CEF 子 Workspace + 共享纯 Rust 叶 crate `stravia-iris-ipc`」布局，使服务端与 Worker 日常构建零 CEF 依赖门槛。
- **零 `AGPL-3.0-only` 传递依赖红线与 CE 零商业污染**：
  - 跨仓共享协议收口于开源仓内独立的 `stravia-worker-contract`（`license = "MIT OR Apache-2.0"`，独立 Semver `1.0.0`），仅承载通用握手、心跳、容量与库存、核心引擎任务、大对象传输授权与命名空间化 `Worker Extension Channel`，**零 `StraviaIris` 字段或商业业务语义**。
  - `apps/stravia-worker` 及全部 `stravia-worker-*`、`stravia-iris-worker-contract`、`stravia-ee-license`、`stravia-iris-ipc`、`iris/` 仅允许从开源 `ce/` 单向依赖 `stravia-worker-contract`；CI 对 `apps/stravia-worker` 的完整传递依赖闭包执行许可证校验，出现任意 `AGPL-3.0-only` crate 即失败阻断。
  - CE 仅支持最多 **1 台在线 Worker**，零 `StraviaIris` 表、协议或界面占位噪点；全部商业扩展沿用 [ADR-0099](0099-centralized-mcp-management-and-http-bridge.md) 的中性扩展缝模式从外部注入。
- **三轴正交节点模型与 Worker 零身份主权**：
  - 不建立独立的持久化 `Worker Pool` 实体；模型层池化复用 `Route` / `Target` 优先级泳道（见 [ADR-0104](0104-worker-engine-targets-and-physical-unit-billing.md)），非路由能力按有效能力、实时槽位与轻量 `tags` 过滤调度。
  - 节点状态拆分为三个正交维度：持久化管理态（`pending` / `active` / `draining` / `disabled` / `revoked`）、内存连接态（`online` / `offline`）与按能力/引擎分槽位的实时负载；**排空（`draining`）**拒绝新任务与新会话但放行在途任务与活跃接管收尾，且不因短暂闪断丢失。
  - Worker 永不持有 `Principal`、API Key、数据库写权限或对象存储长期凭据；所有鉴权、资产落盘、观测与计费主权 100% 留在 Platform。
- **Worker 内置官方公钥离线验签与三方交集授权**：
  - 开源 CE 运行在用户自托管环境中，无法保密官方签名私钥，因此闭源 Worker 绝不信任 Platform 未经官方签名的权限声明；同时 Worker 永不直连公网授权服（兼容内网/无外网 GPU 节点并防止多节点凭据扩散）。
  - Platform 在握手及运行期变更时经控制面透传官方商业凭证（v2 线格式 `STRAVIA2`，兼容存量 v1）：CE 无商业凭证自动落回内置基线；EE `Pro` 由 Platform 单点每 6 小时联网向官方授权服续签 24 小时官方签名订阅租约（绑定 `instance_id` 防跨实例重放）；EE `Enterprise` 透传官方离线永久买断 License（支持可选维护期/版本边界）。
  - Worker 用内置官方 Ed25519 公钥离线验签后，最终生效能力（`Worker Effective Entitlement`）严格取三方交集：`VerifiedOfficialGrant ∩ PlatformNodePolicy ∩ LocalAllowedCapabilities`，资源硬上限取宿主机 `worker.toml` 与 `node_policy` 的 `min`；Platform 策略只能收紧、不能越权放大。
  - 租约或 License 过期或降级时，立即拒绝新商业请求，放行已在途计算推理收尾，并对活跃商业浏览器会话给予 60 秒收尾宽限后强制关闭释放 Profile 锁。
- **配置/凭据分离、进程内嵌安全底线与阶段范围**：
  - 远程节点严格分离只读静态配置 `worker.toml` 与 `0600` 原子轮换的 `credentials.json`（兼容只读挂载与在线双密钥轮换），凭据、传输授权与敏感输入实行类型级脱敏，严禁入日志或抓包。
  - 商业版浏览器控制层 `stravia-worker-iris` 在 `apps/stravia-worker` 进程内直连嵌入，不在宿主机额外监听 loopback HTTP/WS 端口（macOS 与 ARM64 经条件编译降级为不可用 stub）。
  - 首期本地算力引擎仅落地 `audio.cpp`（TTS/STT）；本地生图（`stable-diffusion.cpp`）、`/v1/images/*` 与通用对话 LLM 托管显式移出本阶段，契约与目录保持引擎无关的可扩展性。

## 备选方案与取舍

- **维持开源 CE、闭源 EE、独立 `StraviaWorker` 与独立 `StraviaIris` 四仓分离**：被否。跨仓同步 `stravia-ee-license`、私有扩展协议与原生子进程 IPC 的协作成本过高；双 Workspace Monorepo 既保持零 CEF 日常编译负担，又收敛发布闭环。
- **信任 Platform 自签能力声明，或让每台 Worker 独立直连公网授权服**：均被否。前者在开源自托管环境中可被伪造绕过；后者破坏内网隔离 GPU 节点部署并带来多节点密钥扩散与重复轮询。
- **引入持久化一等 `Worker Pool` 实体**：被否。与既有 `Route` / `Target` 泳道模型重叠，且破坏单目标健康冷却与引用保护语义。

## 影响与约束

- `stravia-worker-contract` 的一切变更必须保持 `MIT OR Apache-2.0` 与零商业污染，并遵守独立协议主版本准入纪律（对齐 [ADR-0093](0093-split-controlled-network-into-stravia-net-with-major-version-admission.md) 与 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md)）。
- 独立部署的 `StraviaUpdater` 在自身仓库内维护与 `stravia-ee-license` v2 线格式、官方公钥及 Golden 测试向量严格对齐的轻量离线验签模块，兼顾跨仓商业鉴权互通与独立构建零私有仓依赖。
