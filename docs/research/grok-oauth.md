# Grok Build unified 登录、模型发现与多轮推理

官方 unified CLI、早期 Grok Build 和第三方 CLIProxyAPI 使用不同的登录路径。以下先列官方客户端实测；[历史 OAuth 对照](#历史-oauth-对照)不代表现行[插件契约](../design/vendor-plugins.md#grok--xai-grok)。

## unified 2.0.25：交互身份、工具回传与回退

2026-12-26，[官方指针](https://x.ai/cli/unified/latest)与 [GCS 备用指针](https://storage.googleapis.com/grok-build-public-artifacts/cli/unified/latest)均返回 `2.0.25`。[Linux x86-64 包](https://x.ai/cli/unified/agent-host-2.0.25-linux-x86_64.zst)与指针的 `Last-Modified` 分别是 2026-12-18 17:39:46 和 17:40:53 UTC；[产品 changelog](https://x.ai/changelog/build) 返回 HTTP 403，日期按对象时间记录。`2.0.15`、`2.0.25` 解压后分别通过官方 SHA-256 校验（[新版校验文件](https://x.ai/cli/unified/agent-host-2.0.25-linux-x86_64.sha256)），新版自报 `grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]`。

以下是实际 CLI 在仅启用 loopback 的网络命名空间里的请求。独立 HOME、XDG 目录、工作区和进程级临时 CA；登录、模型、推理与工具调用指令均由本地 TLS mock 响应。未访问真实账号、认证页或推理服务，不能据此判断在线可用性。

### 启动、模型与单轮推理

- `login --device-auth` 向 `/auth/poll` 发送请求，UA 为 `grok-shell/2.0.25 (linux; x86_64)`，收到模拟授权后显示 `Signed in`。交互 TUI 的 `AvailableModels` 在该 UA 前加 `grok-pager/2.0.25 `，发送 `x-cursor-host-app-name: grok-build-tui`、`x-cursor-client-version: cli-2026.08.11` 与 JSON `{"useModelParameters":true,"doNotUseMarkdown":true}`。`-p` 仍用 `grok-build-headless` 与无 pager 前缀的 UA。Shell 连接提供 `h2,http/1.1`，扩展顺序随连接变化；它不是下面的 agent-host shape。
- 交互 TUI 的 [RunInference 样本](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-interactive.json)与[独立重复连接](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-interactive.repeat.json)均只提供 `h2`。与 `2.0.9` 比较，密码套件、扩展及顺序、组、密钥共享组、签名算法、版本与无 padding 特征相同。JA3 哈希 `d67b094811e5145139d7cea5f014309f`、JA4 `t13d5212h2_b262b3658495_8e6e362c5eac` 不变，`grok` 保持 revision 2。两次 SETTINGS 都为空；等待用户输入的样本在首个 HEADERS 前还有 PING。
- H2 伪头依次为 `:method/:path/:authority/:scheme`。`user-agent: connect-es/1.6.1` 后依次为 `x-cursor-app-domain: agent`、`x-cursor-client-app: cli`、`x-cursor-client-arch: x64`；前两项在 `2.0.15` 的 `-p` 抓包也已出现。交互身份为 `grok-build-tui`、`2.0.25`，agent-host 客户端版本仍取运行时 UTC 日期。实抓为 `application/connect+proto` 双向流，五字节帧头，主请求的 RunRequest、InvokeModel、FinishRun 分别为未压缩、gzip、未压缩。mock 发送带 `prompt_model_metadata` 的 RunReady，再按 invocation ID 返回思考、文本与 InvocationEnd，CLI 显示对应答案。
- 两版 `xai-grok-agent-host.cjs` 的 `RunInference*` / `Inference*` 描述符对比：`RunInferenceRunRequest` 增加 `31 side_call_purpose`，`RunInferencePromptModelMetadata` 增加 `64 is_direct_prose_and_delivery_guidance_capability`，`InferenceExtendedUsageInfo` 增加分析字段 8、9。既有字段号未迁移，不用分析字段替代计费用量。插件仍以 `BidiAppend` + `RunInferenceSSE` 承载推理，复用交互身份；这两个端点及其 seqno 0/1/2 是插件适配，不是这次 CLI 实抓的传输。

### 并行与连续只读调用

使用 `-p --no-memory --tools Read`，只放行 `Read`。同一用户请求内，mock 先在一次响应里给出两个不同 ID 的 `Read`，再给出第三个，目标均为临时工作区测试文件。CLI 真实读取三个文件，三次 `InvokeModel` 的 invocation ID 各异，最后一次请求包含全部三个对应的文件标记。按 [工具请求投影](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-tools.json)，消息字段 4 的调用和字段 `6 → 1` 的结果按 ID 对应，累计数量为 0、2、3；字段 7 的思考片段累计为 0、1、2。插件从本次请求已出现的调用补齐结果字段 `2 tool_name`，不跨请求缓存。这里的并行指同批发出，不证明文件读取在时间上重叠。

### 续接、分叉、返回与回退

[分支投影](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-branches.json)只保留 ID 的相等关系、模式和合成消息标记。先新建父会话，再依次 `--resume` 父、`--fork` 父、`--resume` 父，最后在父会话 TUI 用 `/rewind` 选中最近一问并确认，改写后发送。只有 fork 换了 `conversation_id` 且字段 `28 prompt_cache_key` 等于父 ID；返回父会话没有子分支消息。回退沿用父 ID，保留前两轮，撤回的第三轮问答未进入新请求。首轮 `turn_agent_mode` 为 `unspecified`，以后为 `agent`；后四次出现字段 `12 previous_request_id`。

实抓主流没有单独的用户 ordinal 字段。按用户发问计，父会话从第 1、2 轮分出两个第 3 轮，回退重写第 3 轮；工具返回不增加用户轮次。宿主 ordinal、`trajectory_epoch` 与 `execution_session_id` 不属于 CLI 抓包。插件单测另行比较 epoch 0 与原派生的 RunRequest 字节；epoch ≥ 1 用宿主执行会话 ID 作为 UUIDv5 的输入，不裸发该 UUIDv4，屏蔽旧 `fork_source`，不把不存在的父会话写入字段 28。

## unified 2.0.15：本地登录与多轮分支

**发行依据。** 2026-12-12 读取 [unified 最新指针](https://x.ai/cli/unified/latest) 为 `2.0.15`；指针更新时间为 2026-12-07 21:03:50 UTC，[Linux x86-64 包](https://x.ai/cli/unified/agent-host-2.0.15-linux-x86_64.zst) 的对象时间为当日 21:02:38 UTC。这里以对象时间标记发布日。解压产物与[官方 SHA-256](https://x.ai/cli/unified/agent-host-2.0.15-linux-x86_64.sha256) 一致，`--version` 输出 `grok 2.0.15 (f5c6f2a85b5a, public 1.0.106) [unified]`。

**本地实测。** 在只启用 loopback 的 Linux 网络命名空间中使用独立 HOME、空工作区和临时 CA；本地 mock 终止所有请求，认证信息、模型目录、思考和文本均为合成数据。`grok login --device-auth` 给出 `cursor.com/loginDeepControl` 链接，向 `/auth/poll` 发送含 `uuid`、`verifier` 的 JSON；mock 返回授权结果后 CLI 显示 `Signed in`。没有打开真实登录页或使用线上账号。`AvailableModels` 仍发送 `{"useModelParameters":true,"doNotUseMarkdown":true}`。Shell 版本为 `grok-shell/2.0.15 (linux; x86_64)`，模型请求的版本标记仍为 `cli-2026.08.11`。

使用 `-p`、`--tools ''`、`--no-memory`，经 `CURSOR_API_ENDPOINT` 将内置 agent-host 指向本地服务。主推理为 Connect `RunInference` 双向流。mock 返回带 `prompt_model_metadata` 的 `RunReady`，收到 `InvokeModel` 后依次返回思考、文本与 `InvocationEnd`。下表只统计用户轮次，不含辅助请求。每轮 CLI 均输出对应的合成答案，未执行工具。

| 操作 | 会话（代号） | `turn_agent_mode` | `prompt_cache_key` | `InvokeModel` 中的用户历史 |
| --- | --- | --- | --- | --- |
| `--session-id` 新建 | A | `unspecified` | 无 | 第一问 |
| `--resume` 续接 | A | `agent` | 无 | 首轮问答、第二问 |
| `--resume` + `--fork-session` | B | `agent` | A | 前两轮问答、子分支问题 |
| 再次 `--resume` 原会话 | A | `agent` | 无 | 前两轮问答、父分支问题；不含子分支问答 |

另用带 `effort` 定义与 `low/high` 变体的合成 `grok-4.6` 目录重复上述流程。首轮提示没有可用 effort、忽略 `--reasoning-effort high`，实际发送 `low`；续接、分支及回到原会话时均在 `requested_model.parameters` 观察到 `effort=high`。不据此推断真实账号可选档位。agent-host 上报应用版本 `2.0.15`、客户端版本 `cli-2026.12.12-agent-host`；包内 `xai-grok-agent-host.cjs` 的默认日期来自运行时 UTC 年月日，而非发行日。

**插件边界。** 插件保留 `BidiAppend` + `RunInferenceSSE` 承载，按相同 protobuf 语义处理流。仅在宿主确认的同一会话命名空间内，用按主体与目标隔离的传输标签关联显式 fork 的缓存提示，分支独立发送历史；不会使用父会话作为子会话 ID。依据已有助手文本区分首轮和续接是插件对上述样本的映射，不代表 CLI 对任意历史的判定规则。未模拟 CLI 自有的后台标注、会话存储和 `previous_request_id` 续接状态；未验证真实服务接受度、账号限制或传输指纹。

## unified 2.0.13：模型发现与推理实连

**版本基线。** 2026-12-05，[官方安装器](https://x.ai/cli/unified/install.sh)默认 `unified` 渠道的[发布指针](https://x.ai/cli/unified/latest)与[备用指针](https://storage.googleapis.com/grok-build-public-artifacts/cli/unified/latest)均为 `2.0.13`；当日[产品 changelog](https://x.ai/changelog/build)仍列 `2.0.9`。Linux x86-64 [发布包](https://x.ai/cli/unified/agent-host-2.0.13-linux-x86_64.zst)的对象时间为 `2026-12-05 01:47:15 UTC`，解包后通过 [SHA-256](https://x.ai/cli/unified/agent-host-2.0.13-linux-x86_64.sha256) 校验，`--version` 为 `grok 2.0.13 (c886b8920efa, public 1.0.104) [unified]`。

**已确认的请求构造（静态）。** 在该 ELF 的同一构造路径中，`0xdfafa66` 取 `/aiserver.v1.AiService/AvailableModels` 参与 URL 拼接，`0xdfafacd`–`0xdfafaf1` 把 `content-type` 与 `application/json` 一起传入请求头构造，`0xdfafb89`–`0xdfafba0` 把 `{"useModelParameters":true,"doNotUseMarkdown":true}` 传入请求体构造。这些指令确认该操作构造 JSON 请求，不证明响应使用哪些解码器。仓库中 `2.0.9 unified` 的 [fixture](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-interactive.json)和[重复样本](../../backend/crates/stravia-vendor-grok/tests/fixtures/grok-interactive.repeat.json)属于 `InferenceService/RunInference`；其中的 Connect 压缩头不适用于判定此 RPC 的 HTTP `Content-Encoding`。

**响应解码未实证。** 在仅有 loopback、无凭据的隔离环境运行 [`grok models`](https://docs.grok.com/build/cli/reference)，CLI 提示未认证，退出 0 并列出内置的 `default`；本地 stub 未收到目标请求，未返回准备好的未压缩或 `gzip`、`br`、`zstd`、`deflate` JSON。API key 分支的 `GET /models` 不是 `AvailableModels`。[官方终端认证文档](https://docs.grok.com/build/enterprise#authentication)未给出免凭据进入此 RPC 的本地测试路径。确认某种编码需要 stub 收到目标 RPC 请求并返回带该 HTTP `Content-Encoding` 的合成 JSON，且 CLI 列出其中的唯一模型 ID；退出码、内置目录、二进制中的编码字符串或推理流 fixture 都不满足该判据。

**2.0.13 内嵌 `xai-grok-agent-host.cjs` 静态解包结论。** 从上述通过 SHA-256 校验的 `agent-host-2.0.13-linux-x86_64` ELF 偏移 `0x1aef9c` 解压内嵌 zstd tar 包后，获得 `host-dist/bin/xai-grok-agent-host.cjs`（28.3 MB），其中包含完整 protobuf 描述与运行时模型过滤/参数解析代码：

1. **模型列表过滤（`isRunnableAgentModel`）**：`AvailableModelsResponse.AvailableModel`（字段 `1 name`, `2 default_on`, `3 is_long_context_only`, `4 is_chat_only`, `5 supports_agent`, `6 degradation_status`, `14 supports_max_mode`, `15 context_token_limit`, `16 context_token_limit_for_max_mode`, `19 supports_non_max_mode`, `27 only_supports_cmd_k`, `29 parameter_definitions`, `30 variants`, `35 is_hidden`, `46 requires_data_retention`, `47 reason_for_zdr_consent_block`, `51 is_dev_only`）。官方 daemon（`xai-grok-agent-host.cjs`）的 `toListModelsResponse` 仅按 `isRunnableAgentModel` 过滤：`name.length > 0 && supportsAgent !== false && onlySupportsCmdK !== true && degradationStatus !== DISABLED && !(requiresDataRetention === true && reasonForZdrConsentBlock !== undefined)`；官方 daemon 与 Rust CLI 均不读取 `isHidden`、`isChatOnly`、`isDevOnly`（`AvailableModelsRequest` 未置 `includeHiddenModels`，服务端默认已隐藏非公开项）。插件 `is_runnable_agent_model` 与官方 `isRunnableAgentModel` 严格 1:1 对齐，仅公开官方 CLI 中可选择的模型。
2. **上下文窗口与参数定义（`parameterDefinitions` / `variants`）**：`ModelParameterDefinition` 支持 `enumParameter`（含 `blockedByAdminAllowlist` 过滤）与 `booleanParameter`；`ModelVariantConfig` 携带 `parameterValues`、`isMaxMode`、`isDefaultNonMaxConfig`、`isDefaultMaxConfig`。当 `supportsNonMaxMode === false` 或默认 variant 为 `isMaxMode === true` 时，`requiresMaxMode` 为 `true`，上下文优先取 `contextTokenLimitForMaxMode`，否则取 `contextTokenLimit`（两者均缺失时回退到 `context` 参数值）。
3. **推理档位与 `RunInference` 透传**：`xai-grok-agent-host.cjs` 识别的 effort 参数 ID 为 `EFFORT_PARAMETER_IDS = ["effort", "reasoning", "reasoning_effort"]` 与 `REASONING_PARAMETER_IDS = ["reasoning", "effort", "thought_level"]`。`InferenceRequestedModel` 线格式为 `1 model_id (string)`、`2 max_mode (bool)`、`3 repeated InferenceModelParameterValue { 1 id (string), 2 value (string) }`、`4 built_in_model (bool)`，参数切换沿用 `getDefaultVariant` + `solveParameterChange` + `requiresMaxMode`。
4. **2026-12-06 线上实测抓包对照（官方 2.0.13 CLI + `RunInferenceSSE`/`BidiAppend`）**：使用只读线上凭据（Free 计划账号，token 仅驻留 loopback MITM 内存，零落盘、脱敏日志）完成以下实测：
   - **`AvailableModels` 与 CLI 可选模型对照**：`POST /aiserver.v1.AiService/AvailableModels` 返回 HTTP `200`、`Content-Encoding: gzip`，共 **56 个模型**（JSON 请求体 `{"useModelParameters":true,"doNotUseMarkdown":true}` 与官方 CLI proto 请求体 `28 01 38 01`（field 5 + field 7）均返回同等目录；host HTTP 层已自动解压 gzip）。其中 3 个模型（`claude-fable-5-2`、`claude-fable-5-1`、`claude-fable-5`）带有 `requiresDataRetention: true` 与 `reasonForZdrConsentBlock: "individual_settings_blocked"`。在 PTY 中启动官方 `grok 2.0.13` TUI 打开 `Pick model` 弹窗（`Ctrl+P` → `Switch Model /model`）与 `/model` 选择器，以及执行 `grok -p --model <invalid>` 时，官方 CLI 均精确展示 **53 个可选模型**（剔除上述 3 个 ZDR 阻断模型，`default` + 52 个具名模型），与 `isRunnableAgentModel` 规则完全一致。实测目录中 `context` 参数值均为带单位字符串（`"200k"`、`"256k"`、`"272k"`、`"300k"`、`"500k"`、`"1m"`），effort 档位包含 `"none"` 与 `"max"`，且有 11 个模型 `supportsThinking: false` 但声明了 `reasoning`/`reasoning_effort`/`thinking` 参数。
   - **官方 CLI `RunInference` 线格式**：捕获 `grok 2.0.13`（请求头 `x-cursor-client-version: cli-2026.12.05-agent-host`、`x-cursor-host-app-name: grok-build-headless`、`x-cursor-host-app-version: 2.0.13`、`user-agent: connect-es/1.6.1`）发出的 `RunInferenceRunRequest` field 3 (`requested_model`)：`grok-4.6` 携带 `("effort", "high"|"low")` + `("fast", "false")`，`grok-4.7 --reasoning-effort xhigh` 携带 `("context", "256k")` + `("reasoning_effort", "xhigh")` + `("fast", "false")`，`default` 仅携带 `model_id="default"`。
   - **关键服务端不变量（已修复）**：线上 `api2.cursor.sh` 明确拒绝在 `InvokeModel.request`（`InferenceStreamRequest`）中重复设置 run 级字段，返回 `invalid_argument: invoke_model.request must not set run-scoped fields: requested_model, model_id, conversation_id, invocation_id. They are fixed by run_request for the whole attempt.`。实测官方 `grok 2.0.13` 成功完成 `"OK"` 响应的 `InferenceStreamRequest` 仅携带 field `1`（messages）、`2`（tools）、`4`（model_config）；`stravia-vendor-grok` 已移除 `InferenceStreamRequest` 中的字段 `5/6/7/8`，仅在 `RunInferenceRunRequest` field 3 传递 `requested_model`。
   - **端到端 `RunInferenceSSE` + `BidiAppend` 实测**：移除字段 `5/6/7/8` 后，直接以插件协议对 `https://api2.cursor.sh` 调用 `default`（Free 计划）返回 HTTP `200` → `RunReady`（`resolvedModel = cursor-grok-4.5-high`）→ 推理思考 + `"OK"` → `endFrame = "{}"`；该 Free 账号直接指定 `grok-4.6` / `grok-4.7` 时，官方 `grok 2.0.13` 与 `RunInferenceSSE` 均收到相同的 `ERROR_RATE_LIMITED_CHANGEABLE`（`Model unavailable on Free`）。

## 历史 OAuth 对照

> **范围与证据等级**：本文以 `router-for-me/CLIProxyAPI` 默认分支在 **2026-08-28** 读取的 commit `d36b776c790a4d58027fd4fb434800fb5334bceb` 为实现证据；以 xAI 的公开 OIDC 元数据、xAI 官方文档和 xAI 官方 `grok-build` 源码为协议交叉核验。标记为“实现细节”的内容是 CLIProxyAPI 当前行为，不是 xAI 对第三方代理的承诺；“推断”是根据源码链路作出的解释。本文不包含任何真实 token、cookie 或授权码。

### 1. CLIProxyAPI 的设备授权流程

CLIProxyAPI 当前的 `xai` OAuth 登录是 **OAuth 2.0 Device Authorization Grant（RFC 8628）**，而不是浏览器 Authorization Code + PKCE：

1. `-xai-login` 进入 `cmd.DoXAILogin`，再由 SDK `XAIAuthenticator` 调用 `StartDeviceFlow`、打印验证 URL/用户码并轮询授权。
2. `-oauth-callback-port` 虽然是通用登录参数并传入 `LoginOptions`，但 xAI authenticator 不读取它；当前 xAI 登录不启动本地 callback server，也不生成 PKCE `code_verifier`/`code_challenge`。
3. xAI 端点不是写死 token URL，而是从 `https://auth.x.ai/.well-known/openid-configuration` 发现；CLIProxyAPI 只接受 HTTPS 且主机为 `x.ai` 或其子域名的发现结果。
4. 授权成功后，CLIProxyAPI 从 `id_token` 的 JWT payload **不验签解码** `email` 与 `sub`，不调用 OIDC `userinfo_endpoint`，随后以 `xai-<email>.json`（无 email 时退回 subject 或毫秒时间戳）落盘。
5. 请求阶段，OAuth `access_token` 被放进 `Authorization: Bearer …`。默认非媒体聊天走 `https://cli-chat-proxy.grok.com/v1/responses`；显式 `using_api=true` 才走 `https://api.x.ai/v1/responses`（或显式自定义 `base_url`）。

xAI 官方资料描述的 Grok Build 默认登录则是浏览器 OIDC（Authorization Code + PKCE、loopback callback），并另外提供 Device Code；这是官方 Grok Build 的流程，不应误写成 CLIProxyAPI 当前实现。官方源码的 browser OIDC 流程可作为 Stravia 未来实现 callback/PKCE 的一手参考。

### 2. 版本、入口与调用链

#### 2.1 固定版本

- CLIProxyAPI：`d36b776c790a4d58027fd4fb434800fb5334bceb`，提交时间 `2026-08-28T05:01:42+08:00`。
- xAI 官方 Grok Build（用于协议对照）：`9684fa3cdbf2995e30ea8b9b637f1db008f144fc`，提交时间 `2026-08-27T13:30:20Z`。
- GitHub 永久链接的形式均为 `blob/<SHA>/...#Lx-Ly`，避免默认分支后续变化影响结论。

#### 2.2 CLI 入口

`cmd/server/main.go` 注册 `-xai-login`、通用 `-no-browser` 和 `-oauth-callback-port`，命令分支最终调用 `cmd.DoXAILogin`：

- [CLIProxyAPI `cmd/server/main.go#L75-L103`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/cmd/server/main.go#L75-L103)
- [CLIProxyAPI `cmd/server/main.go#L587-L591`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/cmd/server/main.go#L587-L591)
- [CLIProxyAPI `cmd/server/main.go#L646-L666`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/cmd/server/main.go#L646-L666)

`DoXAILogin` 创建 `sdkAuth.LoginOptions`（含 `NoBrowser`、`CallbackPort`，后者在 xAI 流程中未被消费），然后调用 `manager.Login(ctx, "xai", cfg, authOpts)`：[CLIProxyAPI `internal/cmd/xai_login.go#L12-L43`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/cmd/xai_login.go#L12-L43)。默认服务还把 `NewXAIAuthenticator()` 注册进共享 Auth Manager：[CLIProxyAPI `sdk/cliproxy/service_auth.go#L17-L25`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/cliproxy/service_auth.go#L17-L25)。

调用链（成功路径）为：

```text
-xai-login
  -> DoXAILogin
  -> sdk/auth.Manager.Login("xai")
  -> XAIAuthenticator.Login
  -> XAIAuth.StartDeviceFlow
     -> GET auth.x.ai/.well-known/openid-configuration
     -> POST discovered device_authorization_endpoint
  -> 打开 verification_uri_complete（可关闭自动打开）
  -> XAIAuth.PollForToken（立即一次，之后按 interval 轮询）
  -> parseJWTIdentity(id_token) / CreateTokenStorage
  -> FileTokenStore.Save（xai-<email>.json）
```

对应实现：[CLIProxyAPI `sdk/auth/manager.go#L50-L94`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/manager.go#L50-L94)、[CLIProxyAPI `sdk/auth/xai.go#L16-L36`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/xai.go#L16-L36)、[CLIProxyAPI `sdk/auth/refresh_registry.go#L9-L27`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/refresh_registry.go#L9-L27)。

### 3. 授权入口、发现和参数

#### 3.1 CLIProxyAPI 当前端点

常量定义了：

- issuer：`https://auth.x.ai`
- discovery：`https://auth.x.ai/.well-known/openid-configuration`
- public client ID：`b1a00492-073a-47ea-816f-4c329264a828`
- scope：`openid profile email offline_access grok-cli:access api:access`
- device grant type：`urn:ietf:params:oauth:grant-type:device_code`
- 默认 API base：`https://api.x.ai/v1`
- OAuth 聊天默认代理：`https://cli-chat-proxy.grok.com/v1`

见 [CLIProxyAPI `internal/auth/xai/types.go#L6-L29`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/types.go#L6-L29)。这些是源码中的常量；“client ID 是公开 client”是代码注释的描述，不代表可用于任意第三方应用。

`Discover` 对 discovery 做 GET、要求 `Accept: application/json`，读取 `device_authorization_endpoint` 和 `token_endpoint`，并拒绝非 HTTPS 或非 x.ai 主机：[CLIProxyAPI `internal/auth/xai/xai.go#L46-L110`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L46-L110)。

**实际公开元数据（读取日期同上）**：[https://auth.x.ai/.well-known/openid-configuration](https://auth.x.ai/.well-known/openid-configuration) 当前返回：

- `authorization_endpoint`: `https://auth.x.ai/oauth2/authorize`
- `device_authorization_endpoint`: `https://auth.x.ai/oauth2/device/code`
- `token_endpoint`: `https://auth.x.ai/oauth2/token`
- `userinfo_endpoint`: `https://auth.x.ai/oauth2/userinfo`
- `jwks_uri`: `https://auth.x.ai/.well-known/jwks.json`
- `grant_types_supported`: `authorization_code`、`refresh_token`、`urn:ietf:params:oauth:grant-type:device_code`
- `code_challenge_methods_supported`: `S256`
- `scopes_supported`: 包含 `openid`、`profile`、`email`、`offline_access`、`grok-cli:access`、`api:access`、`team:read`、`conversations:*`、`workspaces:*` 等。

这是服务器此时公开的元数据，端点/支持 scope 可能变化；CLIProxyAPI 的 device 实现只依赖其中两个发现字段。

#### 3.2 Device Authorization 请求与响应

CLIProxyAPI 向发现的 device endpoint POST `application/x-www-form-urlencoded`，参数只有：

```text
client_id=b1a00492-073a-47ea-816f-4c329264a828
scope=openid profile email offline_access grok-cli:access api:access
```

见 [CLIProxyAPI `internal/auth/xai/xai.go#L113-L175`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L113-L175)。响应字段是 `device_code`、`user_code`、`verification_uri`、`verification_uri_complete`、`expires_in`、`interval`；缺少 device code、user code 或两个验证 URI 都报错，token endpoint 仅在进程内附加到结构体而不序列化：[CLIProxyAPI `internal/auth/xai/types.go#L39-L54`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/types.go#L39-L54)。

SDK 随后优先展示 `verification_uri_complete`，否则展示 `verification_uri` 和 `user_code`，除非 `-no-browser` 或系统无可用浏览器：[CLIProxyAPI `sdk/auth/xai.go#L47-L80`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/xai.go#L47-L80)。

#### 3.3 轮询、token 获取与字段

轮询行为：

- `interval` 小于 5 秒时强制使用 5 秒；
- 立即发起第一次 token 请求；
- 总等待上限为 30 分钟，若响应的 `expires_in` 更短则取更短的 deadline；
- `authorization_pending` 继续；`slow_down` 把间隔增加 5 秒；`expired_token`、`access_denied` 和其他错误终止。

见 [CLIProxyAPI `internal/auth/xai/xai.go#L196-L253`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L196-L253) 和 [错误分支 `#L299-L327`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L299-L327)。

每次轮询向 token endpoint POST 表单：

```text
grant_type=urn:ietf:params:oauth:grant-type:device_code
device_code=<一次性 device code>
client_id=b1a00492-073a-47ea-816f-4c329264a828
```

成功响应读取：`access_token`（必需）、`refresh_token`、`id_token`、`token_type`、`expires_in`；源码没有读取或保存响应中的 `scope` 字段：[CLIProxyAPI `internal/auth/xai/xai.go#L255-L327`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L255-L327)。

### 4. 回调、PKCE、state 与账号身份

#### 4.1 CLIProxyAPI 的 xAI device flow 没有本地回调

当前 xAI authenticator 只消费 `LoginOptions.NoBrowser`，不消费通用的
`CallbackPort`。因此：

- 不监听 `127.0.0.1`；
- 没有 `redirect_uri`；
- 不生成或校验 `state`、`nonce`；
- 不生成 PKCE `code_verifier` / `code_challenge`；
- 浏览器只负责打开 `verification_uri_complete`，授权结果由 CLI 持有
  `device_code` 并轮询 token endpoint 取得。

这不是安全功能缺失，而是 RFC 8628 device flow 与 Authorization Code
flow 的不同边界。`device_code` 必须留在 CLI 进程内，`user_code` 可以展示给
用户；两者不能混用。

管理 API 虽把 `xai` 作为可识别的 OAuth provider 名称，但
`RequestXAIToken` 仍直接启动 device flow；响应中的 `state` 是管理端跟踪/取消后台
轮询任务的 session ID，不是 authorization endpoint 回传并校验的 OAuth `state`。
该接口返回 `flow: "device"`、验证 URL、user code 和 expiry：
[CLIProxyAPI `internal/api/handlers/management/auth_files_provider_oauth.go#L511-L621`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/api/handlers/management/auth_files_provider_oauth.go#L511-L621)。

#### 4.2 身份来源不是 userinfo

CLIProxyAPI 在 token 成功响应后把 `id_token` 按 `.` 分段，仅 Base64URL
解码 payload，再读取 `email` 和 `sub`；它没有验证 JWT 签名、`iss`、`aud`、
`exp` 或 `nonce`，也没有请求 discovery 中的 `userinfo_endpoint`：
[CLIProxyAPI `internal/auth/xai/xai.go#L459-L482`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L459-L482)。

这里的值只被用于本地 label、文件名和 metadata，并未在该链路中作为 xAI
服务端授权判据。但若 Stravia 将 email/team/sub 用于权限、租户绑定或账号所有权
判断，必须按 OIDC 规则验证 ID Token，或调用受 access token 保护的官方 userinfo
endpoint；不能照搬这种“只解码不验签”的便利逻辑。

### 5. 凭据落盘与刷新

#### 5.1 存储格式

成功登录返回的 Auth metadata/JSON 包含：

| 字段 | 来源与用途 |
|---|---|
| `type: "xai"` / `auth_kind: "oauth"` | provider 和凭据类型判定 |
| `access_token` | 上游请求 Bearer token |
| `refresh_token` | refresh grant；服务端可能轮换 |
| `id_token` | 本地提取 email/sub |
| `token_type` / `expires_in` | token 响应元数据 |
| `expired` | 由 `now + expires_in` 算出的 RFC 3339 时间 |
| `last_refresh` | 登录或刷新时间 |
| `email` / `sub` | 本地显示和文件命名 |
| `base_url` | 登录时默认为 `https://api.x.ai/v1` |
| `token_endpoint` | discovery 得到的刷新端点 |

结构定义与文件名规则见
[CLIProxyAPI `internal/auth/xai/token.go#L15-L98`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/token.go#L15-L98)；
SDK 组装 metadata 见
[CLIProxyAPI `sdk/auth/xai.go#L90-L132`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/xai.go#L90-L132)。

文件名优先 `xai-<sanitized email>.json`，没有 email 时使用 subject，再没有则使用
毫秒时间戳。父目录以 `0700` 创建。需要注意：xAI `TokenStorage.SaveTokenToFile`
内部使用 `os.Create`，文件最终权限受进程 umask 和既有文件权限影响；它没有像
FileTokenStore 的纯 metadata 分支那样显式以 `0600` 创建文件。这是 CLIProxyAPI
当前实现细节，也是 Stravia **不应照搬**的本地凭据保护缺口：
[xAI 写文件实现](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/token.go#L39-L69)、
[FileTokenStore 对照](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/filestore.go#L90-L157)。

#### 5.2 refresh grant

CLIProxyAPI 在 access token 到期前 5 分钟进入刷新窗口：
[refresh lead 常量](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/types.go#L28-L37)、
[统一刷新判定](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/cliproxy/auth/conductor_refresh.go#L114-L170)。

刷新请求为：

```text
POST <stored-or-discovered token_endpoint>
Content-Type: application/x-www-form-urlencoded

grant_type=refresh_token
client_id=b1a00492-073a-47ea-816f-4c329264a828
refresh_token=<stored refresh token>
```

相同 refresh token 的并发刷新通过 `singleflight` 合并。调用时使用
`context.WithoutCancel(ctx)`，即某个原请求取消后，共享刷新仍可完成：
[CLIProxyAPI `internal/auth/xai/xai.go#L345-L393`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go#L345-L393)。

刷新响应必须含新 `access_token`。只有服务端返回非空值时才覆盖旧
`refresh_token`、`id_token`、`token_type`、email/sub；因此支持 refresh-token
rotation，也不会因服务端省略新 refresh token 而丢掉旧值：
[CLIProxyAPI `internal/runtime/executor/xai_executor_auth.go#L20-L75`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_auth.go#L20-L75)。
refresh 失败时，401/unauthorized 会把凭据标为 unavailable/error；其他失败进入
backoff 并重新调度：
[CLIProxyAPI `sdk/cliproxy/auth/conductor_refresh.go#L500-L600`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/cliproxy/auth/conductor_refresh.go#L500-L600)。

**边界**：当前源码只实现 refresh-token grant。它不会在 refresh token 失效后用
浏览器 cookie 或 SSO session 静默恢复；恢复路径是重新登录。仓库
[issue #4489](https://github.com/router-for-me/CLIProxyAPI/issues/4489)
提出过 cookie/device recovery，但已关闭为 `not planned`，不能把该提案当成现有行为。

### 6. 代理请求如何使用 token

`xaiCreds` 优先取 attributes 中的 API key，否则取 metadata 的 OAuth
`access_token`。所有路径都以标准头发送：

```http
Authorization: Bearer <access_token-or-api-key>
```

见 [CLIProxyAPI `internal/runtime/executor/xai_executor_request.go#L172-L188`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_request.go#L172-L188)
和 [同文件 `#L289-L318`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_request.go#L289-L318)。

非媒体 HTTP chat 的路由规则是：

1. `using_api=true`：使用配置的 `base_url`，为空时使用 `https://api.x.ai/v1`；
2. OAuth 默认 `using_api=false`：空 base URL 或默认 API base 会被改写为
   `https://cli-chat-proxy.grok.com/v1`；
3. 显式非默认 custom base URL 保留；
4. `/responses/compact`、WebSocket、图片/视频有单独路由，不应从 chat 路由外推。

见 [CLIProxyAPI `internal/runtime/executor/xai_executor_request.go#L191-L257`](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_request.go#L191-L257)。

仅当走官方 CLI chat-proxy 时，实现还模拟 Grok Build 客户端身份头，包括
`X-XAI-Token-Auth: xai-grok-cli`、固定 client version、`User-Agent` 和 client
identifier：
[头常量](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor.go#L46-L55)、
[应用条件](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_request.go#L320-L344)。
这些头是 CLIProxyAPI 为兼容当前 Grok Build 服务而复制的**易变实现细节**，不是
xAI 公共 API 契约。

### 7. 两条端到端时序

#### 7.1 CLIProxyAPI 当前 device flow

```mermaid
sequenceDiagram
    actor User as 用户
    participant CLI as CLIProxyAPI
    participant OAuth as auth.x.ai
    participant Browser as 浏览器
    participant Proxy as cli-chat-proxy.grok.com

    CLI->>OAuth: GET /.well-known/openid-configuration
    OAuth-->>CLI: device_authorization_endpoint + token_endpoint
    CLI->>OAuth: POST device/code(client_id, scope)
    OAuth-->>CLI: device_code, user_code, verification_uri[_complete], interval, expires_in
    CLI->>Browser: 打开 verification_uri_complete（可选）
    User->>Browser: 登录并批准
    Browser->>OAuth: 提交 user_code/会话授权
    loop pending / slow_down，直到成功或超时
        CLI->>OAuth: POST token(device_code grant)
        OAuth-->>CLI: pending/slow_down 或 tokens
    end
    CLI->>CLI: 解码 id_token 的 email/sub；落盘 auth JSON
    CLI->>Proxy: POST /v1/responses + Bearer access_token + Grok Build identity headers
    Proxy-->>CLI: SSE/JSON 响应
```

#### 7.2 xAI 官方 Grok Build browser OIDC 对照

官方 Grok Build 默认 flow 是 Authorization Code + PKCE，而不是上图的 device
flow：发现 metadata，生成 S256 PKCE、state、nonce，在 `127.0.0.1` 随机端口
监听 `/callback`，浏览器回跳后校验 state，再用 code + verifier 换 token。远程
机器还支持粘贴 callback URL/code；显式 `--device-auth` 才改用 device flow。

```mermaid
sequenceDiagram
    actor User as 用户
    participant Grok as Grok Build
    participant Callback as 127.0.0.1:随机端口/callback
    participant Browser as 浏览器
    participant OAuth as auth.x.ai

    Grok->>OAuth: OIDC discovery
    Grok->>Grok: PKCE S256 + state + nonce
    Grok->>Callback: bind random loopback port
    Grok->>Browser: /authorize?response_type=code&redirect_uri=...&code_challenge=...
    User->>Browser: 登录并批准
    Browser->>Callback: code + state
    Callback-->>Grok: code + state
    Grok->>Grok: validate state
    Grok->>OAuth: POST token(code, redirect_uri, client_id, code_verifier)
    OAuth-->>Grok: access/refresh/id tokens
    Grok->>Grok: 验证/提取身份并写入 ~/.grok/auth.json
```

一手证据：

- [官方登录编排、loopback 和交换](https://github.com/xai-org/grok-build/blob/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-shell/src/auth/oidc/login.rs#L335-L503)
- [官方 discovery、PKCE、authorize/token 参数](https://github.com/xai-org/grok-build/blob/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-shell/src/auth/oidc/protocol.rs#L300-L429)
- [官方 issuer、client ID 和默认 scopes](https://github.com/xai-org/grok-build/blob/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-shell/src/auth/config.rs#L1-L22)
- [xAI Authentication guide](https://github.com/xai-org/grok-build/blob/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-pager/docs/user-guide/02-authentication.md#L10-L94)
- [xAI Enterprise Deployments](https://docs.x.ai/build/enterprise)

### 8. 与 OAuth 2.0 / OIDC 的对应关系

| 当前行为 | 标准语义 |
|---|---|
| CLIProxyAPI `StartDeviceFlow` + polling | OAuth 2.0 Device Authorization Grant，RFC 8628 |
| `openid` scope + `id_token` | OIDC 扩展；但 CLIProxyAPI 只解码 claim，不完成 ID Token 验证 |
| `offline_access` + `refresh_token` | OIDC/OAuth 离线续期 |
| public client，无 client secret | native/CLI public client 的常见模型 |
| 官方 Grok Build loopback + S256 | OAuth native app Authorization Code + PKCE，符合 RFC 8252 的 loopback 思路 |
| discovery metadata | OIDC Discovery；客户端仍需验证 issuer/endpoint 信任边界 |

### 9. 授权与信任边界

第三方代理的实现不能替代客户端注册许可或官方接入协议。浏览器 PKCE 和设备授权有不同的交互状态；发现文档中的 issuer、HTTPS 端点与目标主机需要独立校验。刷新要处理并发和令牌轮换，不能根据未经验证的 ID Token 做身份判断。

1. **不要复用 xAI/Grok Build 的 client ID，除非 xAI 明确授权 Stravia。**
   公开源码中的 public client ID 不等于第三方注册许可。
2. **不要依赖 `cli-chat-proxy.grok.com` 和模拟客户端 identity headers。**
   官方文档把该 host 定义为 Grok Build inference proxy，但没有承诺第三方代理
   可使用；稳定集成应优先 xAI API key + `api.x.ai`，或取得 xAI 正式 OAuth
   client/onboarding。
3. **不要只解码 ID Token。** 任何身份/租户决策都要验证签名、issuer、
   audience、expiry、nonce/principal，或使用官方 userinfo。
4. **不要明文以普通文件权限写 token。** Desktop 优先 OS credential vault；
   server 使用现有 secret storage/加密边界。若确需文件，原子写入且 owner-only，
   Windows 使用 ACL，不以 Unix `0600` 的表象替代 Windows 权限模型。
5. **不要把 browser PKCE 与 device flow 混成一套 callback 状态。** 两者可以共享
   token/discovery/persistence primitives，但授权交互是两个独立 state machine。

### 10. 安全边界、未知项与风险

1. **第三方授权状态未知**：公开 metadata 和源码证明端点/协议存在，不证明 xAI
   允许 Stravia 或任意代理复用 Grok Build client、subscription token 或
   chat-proxy。上线前必须取得 xAI 的 client registration/使用许可。
2. **scope 不是稳定公共 API**：CLIProxyAPI 只请求六个 scope；官方 Grok Build
   当前还请求 conversations/workspaces scopes。应以分配给 Stravia client 的
   server policy 为准，不硬编码“当前最多 scope”。
3. **access token audience 未由 CLIProxyAPI 检查**：同一个 token 是否同时可用于
   `cli-chat-proxy.grok.com` 与 `api.x.ai`，取决于 xAI 服务端 claims/policy；
   `using_api=true` 是路由开关，不是授权保证。
4. **失败后的请求重试语义需单独验证**：refresh scheduler 已实现，但仓库
   [issue #4046](https://github.com/router-for-me/CLIProxyAPI/issues/4046)
   报告某些 `403 bad-credentials` 可能进入 cooldown 而非 refresh。issue 是观察，
   不是已确认的源码契约。
5. **没有官方 SLA/稳定性承诺**：`auth.x.ai` discovery 属于公开协议面；
   Grok Build identity headers、client version 和 chat-proxy 路由是产品内部兼容面，
   随版本变化风险高。

### 11. 来源清单

#### CLIProxyAPI（固定 commit）

- [xAI constants/types](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/types.go)
- [device flow、token exchange、refresh、JWT claim extraction](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/xai.go)
- [persisted token model](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/auth/xai/token.go)
- [SDK authenticator](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/sdk/auth/xai.go)
- [executor refresh](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_auth.go)
- [request routing/header injection](https://github.com/router-for-me/CLIProxyAPI/blob/d36b776c790a4d58027fd4fb434800fb5334bceb/internal/runtime/executor/xai_executor_request.go)

#### xAI 一手来源

- [OIDC discovery metadata](https://auth.x.ai/.well-known/openid-configuration)
- [Grok Build authentication guide（固定 commit）](https://github.com/xai-org/grok-build/blob/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-pager/docs/user-guide/02-authentication.md)
- [Grok Build OAuth/OIDC implementation（固定 commit）](https://github.com/xai-org/grok-build/tree/9684fa3cdbf2995e30ea8b9b637f1db008f144fc/crates/codegen/xai-grok-shell/src/auth/oidc)
- [xAI Enterprise Deployments](https://docs.x.ai/build/enterprise)
- [xAI Grok Build overview](https://docs.x.ai/build/overview)
- [xAI 开源公告](https://x.ai/news/grok-build-open-source)
