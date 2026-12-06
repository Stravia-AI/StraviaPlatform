---
status: accepted
---

# 商业版 `StraviaBrowser` 工具契约、多会话命名 Profile 与安全出站桥

对齐 [ADR-0044](0044-restore-secrets-in-tool-call-arguments.md)、[ADR-0048](0048-separate-artifact-references-from-transfer-grants.md)、[ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md)、[ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md)、[ADR-0099](0099-centralized-mcp-management-and-http-bridge.md)、[ADR-0102](0102-monorepo-worker-boundary-and-offline-entitlements.md)、[ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) 与 [ADR-0106](0106-builtin-web-fetch-iris-offload-and-offload-policy.md)。

将商业版反检测受管浏览器 `StraviaIris` 以平台工具形态暴露给外层模型与 `/mcp` 时，需要在零侵入社区版（CE）的前提下，同时解决工具声明膨胀、反爬零 DOM 污染观测、长时人工接管协同、单进程命名 Profile 并发复用、双向文件传输隔离以及 SSRF 与凭据隐私防护等难反转架构边界。

## 决策

- **遵循 ADR-0099 零侵入 CE，EE 暴露单一复合工具 `StraviaBrowser` 与三层门禁**：
  - 延续 [ADR-0099](0099-centralized-mcp-management-and-http-bridge.md) 的发行边界：CE 完全不含 `StraviaIris` 枚举、数据库表或路由；商业版 `StraviaPlatformEE` 经由 CE 中性扩展缝（`GatewayExtensionFactory`、`HttpAppExtensions`、`DynamicPlatformToolLoader`、`McpCatalogProvider` 与 `Worker Extension Channel`）和闭源共享契约 `stravia-iris-worker-contract` 注入浏览器能力，全部业务表隔离在 `_stravia_ee_migrations`（见 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md)）。
  - 面向模型与 `/mcp` 暴露单一复合平台工具 **`StraviaBrowser`**（严格 discriminated `action` 分派、`additionalProperties: false`），在透明注入时仅占 1 个工具槽位；与 `StraviaRead` 清晰分工（静态公开页只读抓取优先 `StraviaRead`，有状态交互、表单/文件桥、脚本求值与人工接管走 `StraviaBrowser`），且严禁向模型暴露原始 Cookie 导出/导入或底层 CDP 直通接口。
  - 实施实例级三条件与门：商业 License 具备 `iris_browser` capability **且** EE 浏览器总开关开启 **且** 存在 ≥ 1 台在线、非排空且具有效 `browser` 授权的 `Worker`。API Key 级默认**关闭**，由管理员显式开启并细粒度配置临时会话开关、透明注入（与 CE `Transparent Injection` 总开关取交集，对齐 [ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md)）、`allow_evaluate`、并发会话上限与获授权的 `Named Browser Profile` 列表；内置 Agent（`media-understanding`、`audio-understanding`）保持严格工具白名单，永不获得 `StraviaBrowser`。
- **四视角反检测观测、3 秒 Action-Settle、`16 KiB` 溢出与有界可治理 `evaluate`**：
  - **`observe`（默认交互视角）**：基于原生 CDP `Accessibility.getFullAXTree` 与子 frame 遍历采集，不在页面主 world 注入脚本；元素句柄在 Worker 内绑定 `{ frame, backendNodeId, loaderId }`，导航或 DOM 重渲染后立即返回 `stale_element`，绝不静默错点。
  - **`aria_snapshot(diff)`（层级增量视图）**：按 `(tab_id, selector, options)` 在 Worker 缓存基线，支持 `diff: true` 返回 `full` / `unchanged` / `delta`；URL 变化或增量长度不小于全量时自动回退 `full`，优先原生 AXTree 构建以维持零主 world 污染。
  - **`extract`（正文提取归属 Platform）**：Worker 压缩回传渲染后 DOM HTML（解压硬上限 10 MiB，与 [ADR-0106](0106-builtin-web-fetch-iris-offload-and-offload-policy.md) 保持一致），由 Platform 统一调用 `stravia-web-access`（`Readability` + `htmd`）提取 Markdown/纯文本，既守住闭源 Worker 零 `AGPL-3.0-only` 依赖红线，又与 `StraviaRead` 正文口径完全一致。
  - **`screenshot`（1:1 CSS 重采样与离屏零 DOM `annotate`）**：默认按 CSS 像素 1:1 重采样且最长边 ≤ `2000px`，使视觉坐标可直接喂给 `click_at(x, y)`；`annotate: true` 由 Worker 基于 CDP `DOM.getBoxModel` / `getContentQuads` 直接在 Rust 图像缓冲区离屏绘制编号框并附带不可信图例，绝不向页面 DOM 插入节点，免疫反爬 `MutationObserver`；支持 `if_changed` / `threshold` 变化检测。
  - **Action-Settle 与 `Read Snapshot` 溢出**：导航或交互动作后的首次 `observe` / `aria_snapshot` 自动执行有界静默收敛（待提交主帧导航 → 动作后发起的 fetch/XHR → `150ms` 跨 frame DOM 静默，硬上限 **`3s`** 或剩余预算的一半），无前置动作零等待；交互动作默认返回轻量回执并支持 `observe_after: true`。`observe` / `aria_snapshot` / `extract` / `evaluate` 文本输出超过 **`16 KiB`** 内联上限时，自动写入当前 `Principal` 的 `Read Snapshot` 并返回头部预览与 `stravia://...` 续读路径。
  - **有界、非重试、可治理的 `evaluate`**：向模型开放 `evaluate` 以覆盖复杂 DOM 读写，但强制硬约束：① 默认超时 `10s`（上限 `30s`）、仅允许 `returnByValue: true` 可 JSON 序列化结果并受 `16 KiB` 溢出限制；② 页面导航导致上下文销毁时直接报错，**永不静默重试**；③ 底层归类为 `Mutation`，在人工接管或写保护窗内受控拦截；④ API Key 策略与命名 Profile 双级保留 `allow_evaluate` 开关，并在管理面提示其可读取同源存储与非 `HttpOnly` Cookie。
- **`request_takeover` 非阻塞即返与常规动作对接 ADR-0082 120 秒等待**：
  - AI 主动调用 `request_takeover` 时**非阻塞立即返回**：Platform 签发绑定单会话、默认 `15 分钟` 有效期的 `Takeover Grant`（详见 [ADR-0108](0108-iris-single-stream-fanout-and-takeover-grants.md)），将会话置为 `awaiting_human` 并暂停常规空闲回收，立即向模型返回 `takeover_url` 交付终端用户。
  - 所有常规浏览器动作（`navigate` / `click` / `fill` / `evaluate` / `wait_for` / `wait_for_download` 等）统一纳入 [ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md) 的 `PlatformExecutionPolicy::Bounded`（60 秒同步等待窗、总围栏 ≤ 900 秒）：若动作期间被管理员接管，底层 `iris-remote` 挂起 AI 的 `Mutation` 调用最长 **`AGENT_TAKEOVER_WAIT = 120s`**——60 秒内交还则同步透明续跑；超过 60 秒自动持久化交接为 `stravia://tool-executions/<id>`（客户端断连不取消后台等待）；超过 120 秒仍未交还则由底层 `-32001` 收敛为结构化错误 `controlled_by_human` 告知模型暂停，不踢出人工。
- **按 `Principal` 隔离会话、单 `SharedWorker` 命名 Profile 多会话并发与双向 `Artifact` 文件桥**：
  - `Browser Session` 统一以不透明 URI `stravia://browser-sessions/<uuidv7>` 标识，严格绑定创建它的 `Principal`（跨 `Principal` 一律返回 `session_not_found`，Worker 零 `Principal` / API Key 感知）；默认 10 分钟空闲回收（接管态改按 Grant TTL 保活）、每 `Principal` 4 会话、单会话 16 Tab，单节点/全局上限取 `min(Worker max_sessions, EE License)`。WS 闪断 60 秒宽限内同 `runtime_id` 重连无损保活；超窗、Worker 重启或 `SharedWorker` 崩溃立即标记 `lost` 并返回明确 `session_lost`（绝不静默重启伪装上下文仍在）。
  - 依托 `iris-remote` 单个 `SharedWorker`（持单进程 OS `flock`）原生隔离多个逻辑 `Session`（独立 `TargetOwners` 标签/弹窗归属、视频流、接管态与上传下载目录，仅共享持久 `BrowserContext` 登录态）的能力：`Named Browser Profile` 物理锚定所属 Worker（离线或排空时显式报错，绝不静默降级匿名会话），默认采用 **`concurrency_mode = "shared"`** 支持多获授权会话及 [ADR-0106](0106-builtin-web-fetch-iris-offload-and-offload-policy.md) 的 `stravia_iris_fetch` 无冷启动并发复用；高敏易冲突账号可选 **`exclusive`**（并发冲突立即返回 `profile_in_use`，不长排队），并支持管理员独占 **`maintenance_lock`** 手动登录维护。
  - **双向 `Artifact` 文件桥**：复用 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) 的 `Worker Transfer Grant`（上限 `100 MiB`、绕过压缩中间件）。截图、PDF 与浏览器下载文件经 `PUT /worker/v1/transfers/{token}` 校验魔数与 SHA-256 去重入库为当前 `Principal` 的 `Artifact`；`upload_files` 只接受当前 `Principal` 拥有的 `stravia://artifacts/<id>[]`（严禁任何宿主机路径），经短期只读 `Worker Transfer Grant` 投递至 `VirtualFileHub` / `FileStore`（单批 ≤ 32 文件）。
- **零 loopback 端口进程内直连、强制安全出站桥 SSRF 拦截与可逆脱敏隐私边界**：
  - `stravia-worker-iris` 在 `apps/stravia-worker` 进程内直连嵌入，不在宿主机监听 loopback HTTP/WS 端口（macOS / ARM64 条件编译降级为不可用 stub，对齐 [ADR-0102](0102-monorepo-worker-boundary-and-offline-entitlements.md)）。
  - 无论代理模式为 `none`、`worker_system` 还是 `Explicit`（含 bypass），浏览器全部主文档、重定向与子资源请求均强制经过 Worker 本地安全出站桥：默认执行公网地址策略、DNS 全公网校验与连接固定、逐跳重定向拦截，`Explicit` 代理不可达时 fail-closed 绝不回退直连；`Named Browser Profile` 允许管理员显式声明 `allowed_private_hosts`（精确域名、子域后缀或 CIDR）服务企业内网应用（临时会话默认为空）；云元数据地址（`169.254.169.254`、`fd00:ec2::254` 等）与 Worker 内部管理/CDP/`VirtualFileHub` 端口在桥层硬编码**永禁放行**。
  - 所有源自页面的文本载荷统一包裹 `untrusted_web_content` 提示词注入定界标记；入参方向 `fill` / `type` 复用 [ADR-0044](0044-restore-secrets-in-tool-call-arguments.md) 的 `ReversibleRedaction::restore_stream` 在执行前还原凭据占位符，出参文本自动经 `ReversibleRedaction::protect` 脱敏，同时 Worker 构建 `observe` / `aria_snapshot` 时**硬性屏蔽 `<input type="password">` 明文值**，密码框或 `sensitive: true` 输入在 `Interaction Observation` 与 Worker 诊断日志中统一遮盖为 `[REDACTED]`；二进制 `Artifact`（截图、PDF）明确界定在纯文本可逆脱敏范围之外。

## 备选方案与取舍

- **将浏览器操作拆分为十余个独立工具（open/navigate/click/screenshot 等）**：被否。显著膨胀透明注入与 `/mcp` 工具声明上下文，且破坏与 `StraviaRead` / `StraviaGenerate` 统一的极简复合工具面风格。
- **在页面主 world 注入标注与提取脚本，或在 Worker 侧直接跑 HTML → Markdown**：均被否。主 world 注入触发反爬 `MutationObserver` 暴露自动化特征；Worker 侧直接转 Markdown 会引入 AGPL 依赖风险或制造双份提取逻辑漂移。
- **对命名 Profile 一律强制单会话独占或跨请求长排队**：被否。浪费 `iris-remote` 单 `SharedWorker` 原生多 `Session` 隔离能力，且长排队易占满模型调用预算；以 `shared` 为默认并保留 `exclusive` 与维护锁兼顾并发效率与高敏隔离。
- **完全禁止 `evaluate` 或放任无超时/自动重试执行**：均被否。完全禁用会导致大量复杂前端状态无法完成自动化；无界或静默重试则可能触发重复提交副作用。

## 影响与约束

- `StraviaBrowser` 与 [ADR-0108](0108-iris-single-stream-fanout-and-takeover-grants.md) 共享统一的 `Browser Session` 状态机（`active` / `agent_busy` / `awaiting_human` / `human_takeover` / `closed` / `lost`）与 `Takeover Grant` 契约，并依赖 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) 的 `Worker Extension Channel` 与 `Worker Transfer Grant` 零侵入运行在 CE 控制面之上。
- 安全出站桥必须通过包含回环、RFC1918 私网、云元数据、Worker 内口、DNS Rebinding 与 302 跳转私网在内的专项 SSRF 回归测试门禁，且命名 Profile 的 `allowed_private_hosts` 永不可覆盖硬黑名单。
