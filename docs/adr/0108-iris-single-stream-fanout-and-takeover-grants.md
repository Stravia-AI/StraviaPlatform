---
status: accepted
---

# `StraviaIris` 单上游二进制流扇出与免登录 `Takeover Grant` 接管

对齐 [ADR-0048](0048-separate-artifact-references-from-transfer-grants.md)、[ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md)、[ADR-0099](0099-centralized-mcp-management-and-http-bridge.md)、[ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md)、[ADR-0107](0107-commercial-stravia-browser-tool-and-ssrf-bridge.md) 与 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md)。

商业版受管浏览器需要同时支持管理员在控制台实时旁观/抢占控制，以及终端用户在 AI 遇到登录、2FA 或 CAPTCHA 时无需管理员账号即可安全介入完成操作并交还 AI。在跨广域网反向连接架构下，必须在控制面零阻塞、多观看者带宽受控、CE 前端零商业语义污染以及免登录链接防泄露防窥屏之间建立清晰且难反转的协议与安全边界。

## 决策

- **每被观看会话 1 条上游 Worker 二进制流、Platform 扇出与独立背压重同步**：
  - 复用 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) 的按需独立二进制流通道 `/worker/v1/streams/{stream_token}`（30 秒单次消费令牌 + Worker Bearer 双重鉴权，零拷贝交接给 EE `WorkerExtensionHandler`）：无人观看会话时零编码与连接开销；首个观看者接入时经控制面下发 `OpenStream` 建立唯一上游流，与 Worker 本地 `iris-remote` 1:1 透明保序转发 JSON 信令与 **13 字节大端头**音视频二进制帧；最后一个观看者离开后经 `5s` 防刷新宽限关闭上游流。
  - **多观看者扇出与编解码能力交集**：同一会话的多名观看者（如多名管理员或管理员旁观终端用户）共享唯一上游流，Worker↔Platform 广域网带宽恒定为 **1×**。Platform 汇总全部在线观看者上报的解码能力下发 `Iris.startVideo`——任一观看者仅支持 MSE 即收敛为 `["avc"]`（`playback: "mse"`），全员支持 WebCodecs 时按 `av1 → hevc → vp9 → avc` 优先级取交集；Platform 缓存当前活跃 `video_config` / `audio_config`，在新观看者加入或关键帧切换时严格先于对应二进制帧下发。
  - **角色感知控制权仲裁**：Platform 为每个观看者维护逻辑身份并统一映射上游控制命令，严格执行 **`Admin User > Takeover Grant 终端用户 > Agent`** 优先级；严禁终端用户客户端裸透 `Iris.acquireControl { force: true }`、`Iris.setControlLock` 或任何管理级调用。与底层 5 秒隐形写保护窗、60 秒 WS 闪断重连宽限（画布温和提示「画面重连中…」，同 `runtime_id` 窗内自动重开流恢复，超窗或 `runtime_id` 变更立即收敛 `lost`）以及 [ADR-0107](0107-commercial-stravia-browser-tool-and-ssrf-bridge.md) / [ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md) 的 `120s AGENT_TAKEOVER_WAIT` 无感协同（满 60 秒静默转后台不打扰人工，满 120 秒仅温和更新提示文案而不踢出人工）。
  - **`VIDEO_BACKLOG = 8` 双向独立背压隔离**：Worker→Platform 上游发送侧与 Platform→每个观看者下行侧各自维护有界帧队列 **`VIDEO_BACKLOG = 8`**；任一慢消费者积压超限时仅丢弃该通道的增量帧（`byte0 == 0`），标记 `needs_key = true` 并触发全局节流（`≥ 250ms`）的 `Iris.requestKeyFrame` 实现关键帧重同步，绝不阻塞控制面 WS 或拖垮其他正常观看者。
- **CE 中性 `publicRoutes` 扩展缝与 EE 免登录独立画布**：
  - 延续 [ADR-0099](0099-centralized-mcp-management-and-http-bridge.md) 与 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md) 的零商业污染红线：CE 前端 `#webui-extensions` 仅开放纯中性 **`publicRoutes`** 扩展缝，`+layout.svelte` 在管理员登录重定向与 `AppShell` 包装前优先匹配 `publicRoutes` 并以独立原型直接渲染。
  - EE 后端经 `extra_admin_routes` 挂载 `/api/v1/ee/browser/*`（强制 `require_admin`），经 `extra_public_routes` 挂载免登录接管端点 `/api/v1/ee/browser/takeover/{redeem,stream,release,files}`（全权由 `Takeover Grant` 凭据鉴权）；EE 前端经 `publicRoutes` 注册 `/takeover/:token` 免登录独立画布，严禁渲染侧栏、导航、其他会话、Principal / API Key、Worker、Profile 配置或「终止会话」按钮，仅保留只读防钓鱼地址栏（不可手动输入任意 URL）、本会话 Tab 切换与后退/刷新。
- **`Takeover Grant` 短周期哈希存储、首次认领绑定、永久消费与临时文件隔离**：
  - 参照 [ADR-0048](0048-separate-artifact-references-from-transfer-grants.md) 的 Grant 模式，授权表落入 `_stravia_ee_migrations`（`ee_browser_takeover_grants`），数据库**仅存随机不透明 Token 的 SHA-256 哈希**。可由 AI `request_takeover` 或管理员手动签发，**同一会话同一时刻至多 1 个活跃 Grant**（新签发自动作废旧 Grant）；默认 **`15 分钟` TTL**（期间暂停会话 10 分钟空闲回收，会话关闭或丢失即刻失效）。
  - **首次认领绑定（Bind-on-First-Redeem）与防泄露**：页面加载即静默调用 `POST /api/v1/ee/browser/takeover/redeem` 绑定随机 `claim_id`，下发严格限域的 **`HttpOnly; SameSite=Strict; Path=/api/v1/ee/browser/takeover`** Cookie（HTTPS 下附 `Secure`），同时前端立即执行 **`history.replaceState(null, '', '/takeover')`** 从地址栏与历史记录抹去原始 Token，响应头强制附带 `Referrer-Policy: no-referrer`、`Cache-Control: no-store` 与 `X-Robots-Tag: noindex, nofollow`；媒体 WS 复用该 Cookie 鉴权，严禁在 URL query 中传递 Token。同浏览器刷新或弱网重连凭 Cookie 无损续接；第二台设备打开同一链接一律拒绝并返回 **`409 grant_already_claimed`**，杜绝链接转发后的抢占与窥屏。
  - **交还即永久消费与管理员优先权**：终端用户点击「完成并交还 AI」或「取消（可选一行原因）」后，Grant 立即转为不可逆终态 `completed` / `aborted`（无法再次打开查看 AI 后续操作），并将 `{ outcome, note? }` 写回会话供模型下轮读取；管理员可随时静默旁观、点击「强制接管」（终端画面降级为只读旁观）或经二次确认撤销链接（即时断链并标 `revoked`）。
  - **人工上传仅限会话级临时文件**：接管期间终端用户响应 `<input type="file">` 上传的文件经 `POST .../takeover/files` 流式转发至目标 Worker `FileStore`（单文件上限 **`100 MiB`**），**绝不入库为 `Principal` 的持久 `Artifact`**，随会话关闭自动销毁，防止终端用户的个人证件或验证材料反向泄露给 API Key 侧。
- **极简无感实时交互范式**：
  - 终端用户打开链接即静默完成兑换并直达可输入画布（取消多余确认门槛）；管理控制台在会话处于 `空闲` 或 `等待人工` 时直接点击画布即可无感接管，仅在 `AI 操作中` 或 `外部用户接管中` 保持只读防误触并由顶栏单一主按钮切入。
  - `WebCodecs/MSE`、5 秒写保护、`ADR-0082` 后台交接与 `-32001` 等协议机制全部退出主界面，仅以平静自然语言呈现状态，声音、独占锁、重同步、撤销链接、强制终止与只读流诊断统一收口至控制台 `⋯` 溢出菜单；终端页剩余有效期仅在 `≤ 3 分钟` 时轻声显现。

## 备选方案与取舍

- **每个观看者各自直连 Worker 或在 Worker 侧分别编码推流**：被否。多人旁观会线性放大跨网带宽与 Worker 编解码开销，且无法在 Platform 集中执行 `Admin > Takeover User > Agent` 角色仲裁与凭证隔离。
- **要求终端用户登录管理控制台账号后才能介入完成 2FA/登录**：被否。终端用户通常并非实例管理员，授予管理账号严重违反最小权限原则，且引入过高操作摩擦，破坏 AI 协作闭环。
- **通过 URL query 传递接管 Token 给 WS，或允许同一链接多设备重复打开**：均被否。URL Token 易滞留浏览器历史、代理日志与 `Referer`；允许重复认领会令链接被转发后产生并发抢占与静默窥屏风险。
- **将终端用户在接管页上传的文件收存为 `Principal` `Artifact`**：被否。人工接管常涉及个人身份证明或私密验证材料，入库为 API Key 持久资产会造成越界保留与隐私反泄。

## 影响与约束

- CE 只需在 `#webui-extensions` 增加中性 `publicRoutes` 缝并在路由外壳优先匹配，以及在后端保留 `extra_public_routes` 与 `MaintenanceSweepHook`（供 EE 定期清理过期 `Takeover Grant` 记录），零新增浏览器业务代码或表结构。
- 外网接管链接基址优先取实例 `public_base_url`，未配置时回退请求 `Origin` / `Host`（本机 Desktop 回退 `http://127.0.0.1:<port>`）；上线前须通过端到端测试验证首次认领绑定、第二设备 `409`、交还永久消费、管理员强制抢占及临时上传文件不入 `Artifact` 五项安全不变量。
