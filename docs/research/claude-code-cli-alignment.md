# Claude Code 协议、OAuth、多轮与 Fork 对齐调研

## 2.1.346（2026-12-12，隔离 mock）

[官方 latest](https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/latest) 和 [npm](https://registry.npmjs.org/@anthropic-ai%2fclaude-code) 指向 2.1.346（npm 发布时间 2026-12-11 18:45:41 UTC）。Linux x64 发行包实测版本相同，SHA-256 与[官方 manifest](https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/2.1.346/manifest.json) 一致：`b76dfbed1b73751a5485bb8d44ea15325854909ac82010a77143b6210c220d06`。

- 独立网络命名空间只启用 loopback，空工作区、隔离 HOME 和临时测试 CA。`claude auth login --claudeai` 由本地浏览器桩接收授权 URL，向本机回调返回合成授权码，CLI 完成令牌交换和 bootstrap 并退出 0；用该登录态跑通下述五轮。另用合成过期登录态验证 `platform.claude.com/v1/oauth/token` 刷新。Messages SSE 返回合成思考、签名和文本。授权 URL 多出的 `org:desktop_config` 仅记录，插件不申请桌面配置权限。没有访问生产 API 或验证账号可用性。
- 未指定模型的交互 PTY 实测 bootstrap 为 `entrypoint=cli&model=claude-sonnet-5-5`，SDK 0.128.0、runtime v26.12.1 不变。Opus 5.5 显式 high、Fable 5.2 默认 medium、Sonnet 5 / Mythos 5.1 / Opus 4.8 默认 high，均为 adaptive + updates。`--print` 的 display 为 omitted，不替代交互默认。额外按模型 ID 对照无工具请求，Opus 4.7 为 xhigh，Opus 4.5、Sonnet 4.6、Fable 5 / 5.1 为 high。指定模型名只能验证 CLI 投影，不能证明目录发布了该型号。
- Sonnet 5 有 system-clear-at 而无 tool-changes；Mythos 5.1 无 per-turn-control，Mythos 5.2 有。未复制 CLI 的工作区、自动工具许可或账号特性。以下历史 TLS 夹具仍属于原采集版本，本次未重新测量传输指纹。
- Opus 5.5 使用 `--session-id` 建父会话并 `--resume` 续轮；从第二轮 `--fork-session` 后依次请求子、父、子。默认模式和开启 Message Threads 各五次均返回合成文本；后四次诊断锚点依次指向第 1、2、2、3 次响应，续轮历史包含思考块。跨进程启用线程时五次均为 create，不推断同进程 continue。Wasm 契约另行检查严格追加时的增量、分叉首轮的两份签名与后续父子独立锚点。

### 2.1.334 历史基线

调研与采集日期：2026-12-02。对应实现：`backend/crates/stravia-vendor-claudecode/`。本记录严格区分**隔离抓包实测（Mock 登录，不借用真实账号）**、**官方二进制静态分析**与**未验证项**。

### 1. 官方版本与二进制取证

- 发布源：`https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/latest` 与 npm `@anthropic-ai/claude-code@latest` 均指向 **2.1.334**（`stable` 为 2.1.331）。
- Linux x64 原生二进制 SHA-256：`38f89b5acce0c658cd0145adb53b27bcd26fa046f068d858f2df98c9f0467b05`，`claude --version` 输出 `2.1.334`（`BUILD_TIME: 2026-12-01T17:13:32Z`，`GIT_SHA: 7b0da60fc41d82a38e723aa53bafa6bb7905e1e3`）。
- 嵌入式原生 `cch` 种子常量维持 `0x4d659218e32a3268`，`@anthropic-ai/sdk` 维持 `0.128.0`，运行时版本维持 `v26.12.1`。

### 2. 隔离抓包环境（Mock 登录，零真实凭据）

在临时隔离目录（独立 `HOME`、`XDG_*`、空工作区、`NODE_EXTRA_CA_CERTS` / `SSL_CERT_FILE` 进程级临时 CA）中运行本地 HTTPS CONNECT MITM + Mock 上游：

- 不读取宿主凭据、不触碰真实 Claude 账号、不连接真实 Anthropic 服务；使用合成 OAuth token 与合成 `account_uuid` / `organization_uuid`。
- 在 TLS 握手前直接窥探原始 ClientHello 字节，解密后记录完整 HTTP/1.1 请求头顺序与请求体。
- 对主推理路径执行两次独立冷连接采集（`claude-code.json` 与 `claude-code.repeat.json`，对应 `claude-opus-5-5`），并分别采集 `claude-fable-5-2`（`claude-code-fable-5-2.json`）、`claude-sonnet-4-6`（`claude-code-sonnet-2-1-334.json`）、交互式多轮 + 工具回传 + `/branch` 分叉、CLI `--resume <id> --fork-session`、`CLAUDE_CODE_TETHER_LIVE=1`（Message Threads），以及过期 token 触发的 OAuth refresh 流程。

### 3. 实测结果与 2.1.323 对照

#### 3.1 TLS ClientHello 与 Egress Shape

两次独立冷连接与三款模型的主推理连接 TLS ClientHello 完全一致，并与 2.1.319 / 2.1.323 逐字节相同：

- JA4：`t13d1713h1_5b57614c22b0_7f527383e249`
- JA3 hash：`1523504b38f0fae0d881d4b6554aac1b`
- 17 组 cipher suites，13 个扩展 `[0, 23, 65281, 10, 11, 35, 16, 5, 13, 18, 51, 45, 43]`，groups `[4588, 29, 23, 24]`，key shares `[4588, 29]`，ALPN `["http/1.1"]`，无 padding。
- 结论：**无需修改 `claude-code.json` Egress Shape，`revision` 保持为 `1`**。

#### 3.2 HTTP/1.1 头序、常量、Beta 与请求体键序

- 26 个主推理 HTTP/1.1 请求头名称与顺序与 2.1.323 完全一致，仅 `User-Agent` 更新为 `claude-cli/2.1.334 (external, cli)`。
- 顶层请求体键序（含 `safeguards` 与 `thread`）：
  `model, messages, system, tools, metadata, max_tokens, thinking, context_management, safeguards, output_config, [thread,] diagnostics, stream`。
- 已对齐 `request::KEY_ORDER`，将 `safeguards` 置于 `context_management` 与 `output_config` 之间。
- 22 条实测请求的 `cch` 校验值与插件 `xxhash` + 排除区间算法 **22/22 逐字一致**。
- `anthropic-beta` 在 `claude-opus-5-5` / `claude-fable-5-2` / `claude-sonnet-4-6` 上与 2.1.323 一致；启用 `CLAUDE_CODE_TETHER_LIVE=1` 时在末尾追加 `message-threads-2026-08-12`，与插件一致。

#### 3.3 OAuth 端点与 Scope（实测 + 静态分析）

静态分析（2.1.334 OAuth 配置模块）与过期 token 实测刷新抓包一致观测到：

|项目|旧实现（2.1.323 基线）|官方 2.1.334|
|---|---|---|
|授权地址|`https://claude.ai/oauth/authorize`|`https://claude.com/cai/oauth/authorize`|
|令牌与刷新地址|`https://api.anthropic.com/v1/oauth/token`|`https://platform.claude.com/v1/oauth/token`|
|Bootstrap 模型参数|`claude-opus-4-8`|`claude-opus-5-5`|
|授权 Scope|6 项基础 scope|新增 `user:plugins`、`user:privacy_consents:write`|

实现对齐：

- 更新 `auth.rs` 的 `AUTHORIZE_URL`、`TOKEN_URL`、`BOOTSTRAP_URL` 与新登录 `SCOPE`；在 `lib.rs` 的 `NetworkDeclaration.extra_origins` 中增补 `https://claude.com` 与 `https://platform.claude.com`（保留 `https://claude.ai` 与 `https://api.anthropic.com`）。
- 保守取舍：`RefreshGrant` 仍不硬编码 `scope` 字段，避免已保存旧 refresh token（签发时不含新增 scope）在刷新时被上游拒收 `invalid_scope`。

#### 3.4 多轮对话、工具回传与 Fork 行为（实测）

|场景|观测到的 2.1.334 线上传输行为|
|---|---|
|同轮工具回传（Turn 3a -> 3b `tool_result`）|`X-Claude-Code-Session-Id`、`x-claude-code-prompt-id`、`cc_prompt_index`、`cc_turn_index` 不变；`cc_prev_req` 与 `diagnostics.previous_message_id` 链向 3a；`x-claude-code-sandy-plover` 追加 `Read`|
|进程内 `/branch` 分叉（默认 / Tether）|生成新 `session_id`（`metadata.user_id` 不带 `parent_session_id`）、新 `prompt_id`、`cc_prompt_index` / `cc_turn_index` 递增；**继承父检查点的 `cc_prev_req`、`diagnostics.previous_message_id` 与 `x-claude-code-sandy-plover`**；Tether 模式下直接 `thread: continue` 指向父 `msg_id`|
|跨进程 `--resume <id> --fork-session`（默认 / Tether）|生成新 `session_id`（无 `parent_session_id`）、新 `prompt_id`；**同样继承父检查点的 `cc_prev_req`、`diagnostics.previous_message_id` 与工具账本**；Tether 模式下发送 **`thread: {"type":"create"}` 同时在 `diagnostics.previous_message_id` 中携带父 `msg_id`**|

实现对齐（修复旧实现两处偏差）：

1. **`session.rs` + `lib.rs`**：分叉会话通过 `forked_from_thread_transport_affinity`（回退 `parent_transport_affinity`）在克隆后的 `claude-session-v1` 会话状态中查找父检查点：首轮继承父检查点的 `cc_prev_req` 与 `diagnostics.previous_message_id`，同时生成新的 `prompt_id` 并以 `ThreadMode::Create` 启动独立分支（对齐 `--resume --fork-session`，避免父子分支并发 `continue` 同一父锚点触发 `thread_already_continued`）；分叉会话第 2 轮起沿自身 `thread_tip_v2` 发送 `ThreadMode::Continue`。全新 subagent 因 `claude-session-v1` 为空，不会误继承父诊断锚点；纯分支（仅 `forked_from_thread_transport_affinity`）不在 `metadata.user_id` 写入 `parent_session_id`。
2. **`request.rs`**：`ThreadMode::Create` 不再把 `diagnostics.previous_message_id` 硬编码为 `null`，改为跟随 `context.previous_message_id`（新会话首轮仍为 `null`，分叉或新建回退时正确发送父/前序 `message_id`）。

### 4. 夹具与未验证范围

- [2.1.334 脱敏夹具](../../backend/crates/stravia-vendor-claudecode/tests/fixtures/)包含 `claude-code.json`、`claude-code.repeat.json`、`claude-code-fable-5-2.json` 和 `claude-code-sonnet-2-1-334.json`。早期实连数据见 [2.1.323 的三模型对照](claude-code-fable-5-2.md)。
- 未验证范围：
  - 未针对真实 Anthropic 生产服务执行线上登录、OAuth token 交换/刷新或实时模型推理（本轮约束禁止使用真实 Claude 账号）。
  - 未覆盖 macOS/Windows 原生二进制 TLS 指纹、非 firstParty 网关（Bedrock/Vertex/Foundry）、compaction 后的 `cc_prev_msg`/`cc_prev_prompt_index` 实测路径，以及 UI/Tauri 桌面端交互。
