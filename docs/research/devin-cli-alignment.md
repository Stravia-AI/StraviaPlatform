# Devin CLI 登录、模型发现与 Connect 协议

## `3000.18.13`：隔离 H2 Mock（2026-12-26）

[官方 current 清单](https://static.devin.ai/cli/current/manifest.json) 指向 [Linux x86_64 发行包](https://static.devin.ai/cli/3000.18.13/devin-3000.18.13-x86_64-unknown-linux.tar.gz)，实算 SHA-256 `1edcb419fd3b1327624c2458d7d08db653a7619a6b57831076a7fe6c89f3589d` 与清单一致；`devin --version` 为 `3000.18.13 (ff4183aacc5a)`。[Stable 发布说明](https://docs.devin.ai/cli/changelog/stable) 日期为 **2026-12-25**，修复 `--continue` / `--resume` 忽略命令行 `--permission-mode` 的问题。相对 `3000.17.16`，中间版本还修复了会话时间戳、长会话大请求及续接参数冲突等问题，增加 `computer` 工具和 daemon 自启动等功能。这些发布说明未定义 RPC 协议。

### Mock 实抓

使用未改动的官方程序、隔离 HOME/XDG、空工作区（只读工具场景加入测试文件）、临时 CA 和仅启用 loopback 的网络命名空间，隐藏 nscd，模拟 `server.codeium.com`，不转发。交互测试使用 PTY、`--process-model in-process` 及独立合成凭据；不是登录成功后取得的真实账号。各路径重复两次。[夹具目录](../../backend/crates/stravia-vendor-devin/tests/fixtures/) 中 `devin-interactive{,.repeat}.json` 与 `.resumed` 对照记录同连接握手和推理，`devin-rpc{,.repeat}.json` 汇总不同运行的一元 RPC、工具及分支；分组数字只表示同一组观测内的 ID 相等关系，不是线上 ID。

- **A · 传输**：相对 `3000.15.14`，冷握手 `supported_groups` 从 `[29,23,24,4588]` 变为 `[4588,29,23,24]`，`key_share` 从 `[29]` 变为 `[4588,29]`，因此 [shape](../../backend/crates/stravia-vendor-devin/egress-shape.json) 升到 **revision 3**。票据复用也提供这两个 share。cipher、签名算法、随机扩展顺序策略、ALPN `h2,http/1.1`、H2 SETTINGS、窗口更新及伪头序与下方历史样本一致；冷握手 JA4 `t13d1011h2_61a7ad8aa9b6_f9531d972513`，复用 `t13d1011h2_61a7ad8aa9b6_35d235a1c490`。JA4 未变不代表组顺序和 share 未变。
- **A · 认证**：`auth login --force-manual-token-flow` 的备用流程发出 `ExchangeDevinCLIPKCECode`（`application/proto`，#1、#2），继而 `GetUserStatus`。合成套餐仍触发 `The Devin CLI requires a paid plan`，未完成登录。`chisel` 状态查询的 metadata #12 为 `chisel`，无 #28；交互过程中另有 `devin-cli` 状态查询带 #28。二者 #2、#7 均为 `3000.18.13`。未据此切换插件主登录流程。
- **A · 发现与推理**：未见 HTTP User-Agent。`GetCliModelConfigs` 的 #30 仍为 `[3,4,6,7,8]`；Mock 的 #22 selector 和 #23.#25 router 标记能驱动 `AssignModel`，首次 #1、#2、#3，另一次附带 #5。两个请求 #3 均与随后 `GetChatMessage` #16 相同，后者带 #26。交互推理有 26 个工具定义，#15、#16、#21、#22、#28 均存在；实测大帧为 `application/connect+proto`，flag 1、四字节大端长度、gzip，头序同历史 §1.2。未重测 8192 字节临界点。
- **B · 工具**：Mock 返回 #9 思考、#6 `read`（`file_path` 指向隔离测试文件）、#5=10 及 Connect 结束帧。下一请求中助手 #6、#11 同在，工具结果 #7 与原调用 ID 一致，#3 含测试文件内容。#15.1 与 #16 不变，#15.2 从省略到 1，再到 2，未看到预留标题步。插件新轨迹据此从 0 连续递增，不改写已保存的 `next_steps`。
- **C · 分支**：两次独立执行 `初始请求 → /fork 1 → 分支请求 → /revert 1 → 新请求 → 重启 --continue → 续问`。终端分别确认 `Session forked` 和 `Reverted`。在这个分叉点，分支请求沿用两项 ID，步数 1；回退后两项均换新，步数 0；重启续接携带历史，但又换两项 ID，步数 0。未单独实测 `--resume <id>`，不能外推到所有分叉点。TLS 票据复用与会话续接互不等价。

### 静态证据与插件边界

对照已验哈希的 `3000.17.16` 和 `3000.18.13` Linux 二进制，两者均含上述五条 RPC 路径、`https://server.codeium.com`、`application/connect+proto`、`/forkFromStep` 与 `/revert/execute` 字符串。新版 ELF 已剥离符号，未取得完整 protobuf 描述符；上述字段来自请求解帧或合成响应触发的行为。未确认 `AssignModel` #5、推理 #22/#28 的完整语义，未伪造这些字段。模型目录由上游动态返回，未验证生产模型、付费权益、主登录或真实服务接受度。

宿主已按世代隔离 `transport_affinity`。普通请求在 epoch 0 保留原生 ID 派生；epoch ≥ 1 将 `execution_session_id` 与可用的 `transport_affinity` 组合，通过原有两个独立命名空间派生 ID。执行键缺失时用亲和键与世代号，显式非法时不复用会话。A→B→A 不复用旧步数和 cascade 绑定。

插件用 `Scope::Conversation` 的 `devin-session-v1` 随检查点保存两项 ID、下一步、路由分配和重试标识。同一世代内，显式 fork 继承检查点状态；同会话回退重发则把 `atomic_admission_id` 加入派生种子，换新两项 ID，从第 0 步重新分配路由。同一 `model_turn_id` 重试不重复推进步数。旧 `Scope::Provider` 的 `devin-business-v1` 无法证明数据属于哪个检查点，保留原值但不导入；升级前没有新快照的会话从第 0 步开始。

跨签发域剥离由宿主负责，单测用共享 replay 变换验证剥离后 #12、#18 不回流，明文 #11 和工具配对保留；未实连跨账号服务。

## `3000.17.16`：离线模拟（2026-12-12）

[官方安装脚本](https://cli.devin.ai/install.sh) 默认读取的 [current 清单](https://static.devin.ai/cli/current/manifest.json) 与 [Stable 发布说明](https://docs.devin.ai/cli/changelog/stable) 一致：`3000.17.16`，发布日期 **2026-12-09**。[Linux x86_64 发行包](https://static.devin.ai/cli/3000.17.16/devin-3000.17.16-x86_64-unknown-linux.tar.gz) 实算 SHA-256 `5cba0c2d804949ef864fc6933efd61fddfd0b413fbc4d66e8c9a966895f6b9f1` 与清单一致，`devin --version` 输出 `3000.17.16 (fd34b432f577)`。

- **官方客户端实测**：独立空 HOME、XDG 目录、空工作区、仅 loopback 的网络命名空间。进程使用临时 CA，本地 mock 不转发请求。`devin auth login --force-manual-token-flow` 在此环境进入 Windsurf 备用登录页；提交合成代码后，客户端以 `application/proto` 调用 `ExchangeDevinCLIPKCECode`（字段 1、2），收到合成会话响应后调用 `GetUserStatus`。该请求 `ClientMetadata.#1` 为 `chisel`，`#2` 与 `#7` 均为 `3000.17.16`。插件据此更新共享版本字段。
- **实测限制**：客户端没有接受合成账号的套餐状态，返回 `The Devin CLI requires a paid plan`。未绕过校验，未完成真实 CLI 登录、模型发现、推理或交互式 `/fork`。备用流程不是插件使用的 Devin PKCE 主流程，未据此改变登录机制。未访问真实账号或向生产 API 发送请求，也未重新验证新版传输形态。
- **插件离线契约**：`devin_real_wasm_inference_matches_interactive_tls_and_http` 使用合成登录兑换和推理响应，独立检查 `AssignModel` 与 `GetChatMessage` 的版本字段；传输对照仍为下方历史样本。`devin_reasoning_fork_replays_only_the_selected_branch` 使用 Chat 完整历史重放、`high` 档位和合成 Connect 思考、正文与结束帧：父会话连续两轮，子会话从第一轮答复分叉请求，再续父会话，检查分支提示、回复及思考互不串入。此处的分叉是插件请求历史分叉，不是对官方 CLI 会话存储或命令的验证。

## 历史记录：`3000.15.14`

- 采样日期：`2026-11-28`
- 采样目标：官方 Devin CLI（`chisel`）`3000.15.14`（commit `cfa79668e1a5`，Linux x86_64 压缩包 SHA-256 `d219f885…13f28`）
- 对照基线：`3000.11.3`，出站形态 `revision: 1`。
- [插件实现](../../backend/crates/stravia-vendor-devin/) · 下文为当时的取样结果；同名夹具与出站形态已更新至本文首节版本。

### 1. 传输层与出站形态（TLS / HTTP/2 / Connect-RPC）

#### 1.1 TLS 与 HTTP/2 协商变化（`revision: 1 → 2`）

旧版 `devin.json`（`revision: 1`）在仅允许 HTTP/1.1 的捕获环境中录制，记录了 `alpn.http = []`、`key_shares = ["X25519MLKEM768", "X25519"]` 与空的 `http2` 配置。使用支持 ALPN `h2` 的隔离本地 TLS 服务器重新捕获 Devin CLI `3000.15.14` 交互式冷启动（无 TLS ticket）与复用连接（启用 ticket + GOAWAY 重连）各两组独立样本后，实测如下：

| 维度 | 冷握手（`devin-interactive{,.repeat}.json`） | 票据复用（`devin-interactive.resumed{,.repeat}.json`） |
| --- | --- | --- |
| ALPN offer / negotiated | `["h2", "http/1.1"]` / `h2` | `["h2", "http/1.1"]` / `h2` |
| JA4 | `t13d1011h2_61a7ad8aa9b6_f9531d972513` | `t13d1011h2_61a7ad8aa9b6_35d235a1c490` |
| `supported_groups` | `[29, 23, 24, 4588]` (`X25519`, `secp256r1`, `secp384r1`, `X25519MLKEM768`) | `[29, 23, 24, 4588]` |
| `key_share_groups` | `[29]` (`X25519`) | `[4588, 29]` (`X25519MLKEM768`, `X25519`) |
| PSK extension `41` | 无 | 有 |
| HTTP/2 `SETTINGS` | `[[2, 0], [4, 2097152], [5, 16384], [6, 16384]]` | 同左 |
| HTTP/2 初始 `WINDOW_UPDATE` | `stream_id = 0`, `increment = 5177345` | 同左 |
| 伪头顺序 | `:method`, `:scheme`, `:authority`, `:path` | 同左 |

线上 `https://server.codeium.com` 同样协商 `h2` / TLS 1.3。该批次对应的出站形态升级至 `revision: 2`，启用 `alpn.http = ["h2", "http/1.1"]`、`key_shares = ["X25519"]` 以及上述 HTTP/2 参数。

#### 1.2 请求头顺序与 Connect-RPC Gzip 压缩阈值

逆向二进制压缩路径并对照实测抓包确认：

- **Connect 请求体压缩阈值**：当 `GetChatMessageRequest` 序列化后的 protobuf 字节数 `>= 8192`（`0x2000`）时，CLI 将 Connect 帧标志位设为 `0x01`（gzip 压缩），并在 `sentry-trace` 与 `content-type` 之间插入 `connect-content-encoding: gzip`；低于 `8192` 字节时保持未压缩（`flag = 0x00`）并省略该头。线上 `server.codeium.com` 实测对两种帧均返回 HTTP 200。
- **交互式 `GetChatMessage` 头部顺序（H2）**：
  1. `:method`, `:scheme`, `:authority`, `:path`
  2. `authorization: Basic <token>-<token>`
  3. `sentry-trace: <32hex>-<16hex>-1`
  4. `connect-content-encoding: gzip`（仅当 `proto.len() >= 8192`）
  5. `content-type: application/connect+proto`
  6. `connect-protocol-version: 1`
  7. `accept: */*`
  8. `accept-encoding: gzip`
  9. `content-length`
- **一元 RPC（`GetCliModelConfigs`、`AssignModel`、`GetUserStatus`）**：均携带 `authorization`、`content-type: application/proto`、`connect-protocol-version: 1`、`accept: */*`、`accept-encoding: gzip`；宿主侧同步启用 `response_decoding(&[Coding::Gzip])`。
- **`ClientMetadata`**：`field_2` 与 `field_7` 更新为 `3000.15.14`；`field_12` 与 `field_28` 仍为 `chisel`；`field_1` 在 `GetChatMessage`、`GetCliModelConfigs` 与 `AssignModel` 中均为 `devin-cli`，在 `GetUserStatus` 中为 `chisel`。`GetCliModelConfigs` 仍携带 `#30 = [3, 4, 6, 7, 8]`。
- **OAuth PKCE 常量**：`CLIENT_ID`（`3GUryQ7ldAeKEuD2obYnppsnmj58eP5u`）、`/auth/cli/continue`、`ExchangeDevinCLIPKCECode`、`chisel-show-auth-token`、`cli_pkce_marker` 均未变化。

### 2. `GetCliModelConfigs` Protobuf Schema 与线上元数据异常根因

通过逆向 `ClientModelConfig` / `ModelInfo` / `ModelFeatures` / `ModelFamilyMetadata` / `ModelDimension` 字段表并对照线上真实 `GetCliModelConfigs` 响应（带 `#30 = [3, 4, 6, 7, 8]` 共 781 条，覆盖 55 个模型家族），定位四类异常根因：

#### 2.1 字段实证映射

| 路径 | 语义 | 备注 |
| --- | --- | --- |
| `ClientModelConfig.#1` | `label` | 展示标签，如 `"GLM-5.2 High"` |
| `ClientModelConfig.#4` | `disabled` | 为 `1` 表示当前账号不可调用；实测对禁用模型发起 `GetChatMessage` 返回 Connect trailer `not_found: This model is no longer available for your account.` |
| `ClientModelConfig.#5` | `supports_images` | 顶层图片支持标记 |
| `ClientModelConfig.#10` | `provider` | 上游提供商枚举：`1=cognition`, `2=openai`, `3=anthropic`, `4=google`, `5=xai`, `6=deepseek`, `7=moonshot`, `9=zhipu`, `11=nvidia`, `13=meta` |
| `ClientModelConfig.#18` | `max_tokens` | 顶层上下文窗口（禁用条目常省略） |
| `ClientModelConfig.#22` | `model_uid` | `GetChatMessageRequest.#21` 期望的 selector |
| `ClientModelConfig.#23.#4` | `ModelInfo.max_tokens` | 完整上下文窗口（可作为 `#18` 兜底） |
| `ClientModelConfig.#23.#6.#11` | `ModelFeatures.supports_images` | 除 4 个内部辅助伪条目外与顶层 `#5` 完全一致；proto3 省略 `false`，因此 `ModelFeatures` 存在且未置 `1` 时可明确判定纯文本 |
| `ClientModelConfig.#23.#6.#12` | `ModelFeatures.supports_tool_calls` | 工具调用支持 |
| `ClientModelConfig.#23.#6.#15` | `ModelFeatures.supports_thinking` | 思考能力支持 |
| `ClientModelConfig.#23.#13` | `ModelInfo.max_output_tokens` | 最大输出 token 上限 |
| `ClientModelConfig.#23.#20` | `ModelInfo.harness_uids` | `repeated string`，用于标识可用 harness（如 `fusion`），**并非**默认模型标记 |
| `ClientModelConfig.#23.#23` | `ModelInfo.model_family_uid` | 家族聚合 ID；无此字段者为内部伪条目（`subagent-default`、`session-titler` 等） |
| `ClientModelConfig.#23.#25` | `ModelInfo.is_model_router` | 为 `1` 时需先调 `AssignModel` 获取 `assignment_jwt` |
| `ClientModelConfig.#30.#1` | `ModelFamilyMetadata.model_family_label` | 官方家族展示名（如 `"Claude Opus 5"`、`"Nemotron 3.5 Lightning"`） |
| `ClientModelConfig.#30.#2` | 家族维度键值表 | `Effort` / `Reasoning Effort`（`No Thinking`/`None`/`Minimal`/`Low`/`Medium`/`High`/`XHigh`/`Max`）、`Fast Mode` / `Speed`（`order == 1`）、`1M Context`（`order == 1`）、`Thinking`（`order == 1`） |
| `ClientModelConfig.#31` | `is_default_model_in_family` | 上游权威家族默认 selector 标记 |
| `ClientModelConfig.#32` | `ModelDimension` | `#1` 维度名（`Input`/`Cached input`/`Output`）、`#2` `f32` 单价、`#3` `"1M tokens"`、`#6` `kind = 1`（价格维度） |

#### 2.2 四类异常根因与修复对照

1. **大量模型元数据缺失与幽灵模型**：旧实现在 `discover()` 中无条件追加 17 条硬编码 `STATIC_MODELS`。免费层账号上游仅启用 `swe-1-6-slow`、`swe-2-flash-medium` 及若干内部伪条目，其余旗舰模型均带 `#4 disabled = 1`；硬编码追加导致 14+ 个不可调用幽灵模型（含已不存在的 `deepseek-v4`、`gemini-3-1-pro`）以 `entry = None` 注入数据库，缺失 `context_window`、价格与提供商字段。**修复**：移除 `STATIC_MODELS`，严格信任线上 `GetCliModelConfigs` 返回的启用模型。
2. **`Claude Opus 5` / `Claude Sonnet 5` 缺图片输入模态**：一方面 `STATIC_MODELS` 以 `entry = None` 注入并由旧 `discovered_model()` 强行写入 `modalities: {"input": ["text"], "output": ["text"]}`，覆盖了 Stravia 规范目录中的图片模态；另一方面解码器此前只读取顶层 `#5` 而忽略 `ModelFeatures.#11`。**修复**：合并 `#5` 与 `ModelFeatures.#11`（当两者与 `ModelFeatures` 均缺失时省略 `modalities`，避免覆盖规范目录），并移除幽灵注入。
3. **推理强度缺失（`未登记`）与无后缀档位解析失败**：旧实现仅依赖 selector 尾缀，既忽略 `#30`（`ModelFamilyMetadata`）中的 `Effort`/`Reasoning Effort`、`Fast Mode`/`Speed`、`1M Context`、`Thinking`，也未识别 `-lightning` 速度尾缀（且对 `glm-5-2`/`glm-5-2-1m` = High、`swe-1-7` = Max 这类无档位尾缀 selector 无法反向路由）。此外 `STATIC_MODELS` 对多数家族只注入 1 条 selector，导致所有家族落入 `< 2` 档位而写入空数组 `[]`。**修复**：完整解析 `#30` 与 `-lightning` 速度标志，在 `SelectorTable` 中持久化 `effort_selectors` 显式映射供 `resolve_selector` 优先查表（并保留对旧元数据的尾缀回退）；单档位/不可切换模型保持 `reasoning_efforts: []` 以 fail-closed 隐藏无效选择器。
4. **默认模型误选、Provider 枚举不全与输出上限缺失**：旧实现误把 `#23.#20`（`harness_uids`）当作默认标记；`devin_upstream_provider_name` 缺少 `5=xai`、`6=deepseek`、`11=nvidia`、`13=meta`；未解码 `#23.#4`（`ModelInfo.max_tokens` 兜底）与 `#23.#13`（`max_output_tokens`）。**修复**：改用 `#31`（`is_default_model_in_family`）驱动默认选择（在 1M 池场景同步按家族默认档位对齐），补全 10 个已实证提供商枚举，补充 `ModelInfo.max_tokens` 兜底与 `max_output_tokens` 输出。
