---
status: accepted
---

# 全版本内置 Web Fetch、EE Iris 动态补强与能力卸载三档策略

补充 [ADR-0002](0002-web-access-provider-seam.md)；对齐 [ADR-0017](0017-rename-web-research-to-web-search-and-split-tool-identities.md)。

在既有实现中，CE 默认 `WebProviderRegistry` 为空导致普通公网 HTML 页面无法经 `StraviaRead` 读取，且前置 `.no_proxy()` 探测会在反爬或需代理环境下提前阻断抓取。引入 `Worker` 后，需要确立零 Worker 独立可用、EE `StraviaIris` 动态渲染补强与平台媒体预处理卸载的安全和回退边界。

## 决策

- **全版本内置轻量 HTTP Fetch 与独立抓取代理（补充 ADR-0002）**：
  - 废除前置 `.no_proxy()` 双探，确立统一二段式网页读取模型：所有版本（CE 与 EE）均由 Platform 原生内置轻量 HTTP 抓取与 HTML → Markdown 提取作为第一阶段，零 Worker、零外部配置即可开箱读取静态公网网页与文件。
  - 保持 [ADR-0002](0002-web-access-provider-seam.md) 边界不变：CE `WebProviderRegistry` 依然默认为空，不把内置 HTTP 暴露为可增删的外部 Web Provider；`WebProviderFactory` 与 `fetch_provider_ids` 继续作为第二阶段补强扩展缝，兼容 EE `StraviaIris` 与未来第三方抓取服务。
  - 联网搜索配置新增独立「抓取代理（`ProxySelection`）」，统一覆盖 Platform 侧发起的全部公网 HTTP(S) 读取（内置网页抓取、`:raw`、`:download` 与公网媒体拉取）：选显式代理时不静默回退直连；直连或命中代理 bypass 时强制执行公网地址策略、DNS 全公网校验、连接地址固定与 5 跳逐跳重定向复验。
- **EE `StraviaIris` 条件升级与域名级强制规则**：
  - 商业版通过 `WebProviderFactory` 注入 `stravia_iris_fetch`（CE 完全不含）。第一阶段遇反爬状态码（`401` / `403` / `429` / `503`）、SPA 空壳或 JS 挑战页、或 Platform 侧连接/TLS/超时失败时自动升级；`404` / `410` 与 SSRF 策略拦截直接失败，绝不升级浪费浏览器资源。
  - EE 支持有序域名规则（精确域名或子域通配 + 可选路径前缀，禁正则防 ReDoS），按规则跳过第一阶段直接走「无状态匿名 Iris」或「受控已登录命名 Profile」；`:raw` 与 `:download` 始终留在 Platform 执行原始字节获取，不绕经浏览器脚本渲染。
  - 匿名抓取在匹配在线 Worker 间按实时空闲槽位动态调度并用完清态；绑定持久化命名 Profile 的抓取物理锚定至持有该 Profile 磁盘状态的所属 Worker，该节点离线、排空或正处于管理员维护锁时**必须显式失败**，绝不静默降级到无登录态 HTTP 返回登录墙假内容，同时按 API Key 授权范围控制已登录 Profile 的复用边界。
- **独立代理单一事实源、Worker 纵深 SSRF 桥与正文提取归属 Platform**：
  - `stravia_iris_fetch` 独立配置代理，**绝不继承** Platform 联网搜索抓取代理（跨机部署下 Platform 本地或内网代理对远程 Worker 往往不可达）；命名 Profile 抓取以该 Profile 自身代理配置为单一事实源。
  - Worker 侧所有 `web_fetch` 浏览器会话一律强制经过本地安全出站桥，对主文档、重定向跳与子资源逐一执行公网地址校验与 DNS 固定，封堵回环、私网、链路本地与云元数据地址（显式代理不可达时直接失败，不回退直连）。
  - Worker 仅负责动态渲染并回传压缩 DOM HTML（解压硬上限 10 MiB），HTML → Markdown 清洗、截断与 `Read Snapshot` 封装 100% 留在 Platform 执行：既避免闭源 Worker 依赖 `AGPL-3.0-only` `stravia-web-access`，又保证全平台正文抽取口径一致。
- **轻量媒体预处理留本地与三档 `Offload Policy` 卸载缝**：
  - 现有图片 Lanczos3 归一化（≤ 5 MiB）与 Office 文档提取在 Platform `spawn_blocking` 中毫秒级完成，首期保留本地不迁入 Worker（避免跨网往返开销与双端编解码一致性维护）。
  - 在预处理边界与契约层建立通用卸载缝并确立三档 `Offload Policy`：存在 Platform 等价本地实现时支持 `local_only`（默认）、`prefer_worker`（合格 Worker 不可用时自动回退本地）与 `worker_only`（显式报错以保护低配网关宿主机）；无本地等价实现的重媒体能力恒 fail-closed。
- **管理面观测可见、对外契约零泄露**：执行位置（本地 / Worker 卸载 / 回退本地）、命中节点、抓取阶段与回退原因以结构化诊断元数据写入平台工具观测；返回给外层模型与客户端的 `StraviaRead` 契约绝不暴露内部 `worker_id`、部署拓扑、命名 Profile 标识、代理配置或回退过程（对齐 [ADR-0017](0017-rename-web-research-to-web-search-and-split-tool-identities.md)）。

## 备选方案与取舍

- **在 Worker 侧执行 HTML → Markdown 转换并继承 Platform 抓取代理**：被否。将引发闭源 Worker 触碰 AGPL 依赖或维护双份抽取算法漂移，且 Platform 本机代理对远程节点常不可达。
- **命名 Profile 所属 Worker 离线时自动回退无登录态 HTTP**：被否。会静默返回登录跳转页或残缺正文，既误导外层模型又掩盖受管环境异常。
- **首期即把轻量图片与 Office 提取全量卸载到 Worker**：被否。为 ≤ 5 MiB 的毫秒级任务叠加网络传输、Transfer Grant 往返与双端维护成本得不偿失。

## 影响与约束

- Phase 1 先在 CE 交付全版本内置 HTTP 抓取、独立抓取代理与三档卸载缝，确保零 Worker 环境独立可用；Phase 2 在 EE 经 `WebProviderFactory` 无缝挂接 `StraviaIris` 动态补强与域控规则，无需改动公开工具契约。
