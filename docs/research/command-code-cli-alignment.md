# Command Code CLI 1.82.1 → 1.100.3

2026-12-26 核对 [npm registry](https://registry.npmjs.org/command-code)：`latest` 为 `1.100.3`（2026-12-24 01:52 UTC）。按 `dist.integrity` 校验 [1.82.1](https://registry.npmjs.org/command-code/-/command-code-1.82.1.tgz) 和 [1.100.3](https://registry.npmjs.org/command-code/-/command-code-1.100.3.tgz)，对比 `dist/cli.mjs`。旧线缆基线来自此前的交互夹具，未重新运行旧版。

在 Linux x86_64 的独立用户、挂载和网络命名空间中只启用 loopback，隐藏 nscd，隔离 HOME、XDG、工作区及临时目录。以 Node.js 24.22.3 启动 npm 安装的 `dist/index.mjs`，使用占位 API key、`COMMANDCODE_SANDBOX=true`、本地 HTTPS `COMMANDCODE_API_URL` 和进程级 `NODE_EXTRA_CA_CERTS`。启用 `CMD_ZDR=1`，项目关闭 taste 学习。服务端只返回合成数据，不转发。**下文实测的是 CLI 发出的请求，不证明线上接受、订阅权益或实际用量。**

## A · 启动、目录和单轮生成

在 120×40 PTY 运行 `cmd --trust --skip-onboarding --no-auto-update`，输入 `Reply OK`。两次独立进程均收到本地 HTTP 200 NDJSON `text-delta`、`finish`。只选取带完整工具和用户输入的主请求，排除辅助生成、遥测和公告。见插件 [fixtures](../../backend/crates/stravia-vendor-command-code/tests/fixtures/) 下 `command-code-interactive{,.repeat}.json` 和 `command-code-startup.json`。

- 生成、指纹、生命周期、`whoami`、`billing/credits`、`billing/subscriptions` 从 `/alpha/` 迁移到 `/v1/`。`/v1/usage/summary` 来自新版包的 `USAGE_SUMMARY`，没有用真实账期触发。`/v1/agent/generate` 不是本次主请求。
- `POST /v1/generate` 保持 `User-Agent: cli`、双值 JSON Content-Type、HTTP/1.1 Content-Length；`x-command-code-version` 改为 `1.100.3`，在 `x-cli-environment` 和 `x-project-slug` 之间新增 `x-cli-surface: cli`。本次无 `x-cli-surface-version`。早期 `whoami`、指纹和 `cli_session_exists` 不带 surface，稍后的 `whoami` 与账单请求带 surface。插件按首次账号检查及随后账单请求构造，不发送 `cli_installed`、`cli_first_message` 或遥测。`command-code-startup-attempted-v1` 是插件的会话 CAS 键，不是 CLI 事件；仍按安装与会话身份去重。
- 目录仍为 `GET /provider/v1/models?view=client`，实抓为 Node fetch，不带账号凭据。CLI 会用内置目录版本发条件请求；插件没有该缓存，不伪造 ETag 或附带条件请求的缓存头。mock 未提供可用远程目录，主请求采用内置 `deepseek/deepseek-v4.1-flash`（旧夹具为 `deepseek/deepseek-v4-flash`）。包内 `parseModel`、`rankedAccess` 仍使用 `context_length`、`maxOutputTokens`、`reasoningEfforts`、`minimumPlan` 和既有套餐顺序。插件继续按订阅过滤远程目录，不把 CLI 默认模型当作账号可用证明。
- 顶层仍为 `config/memory/taste/skills/permissionMode/threadId/params`，标准模式无 `mode`。`params` 观察到 `model/messages/tools/system/max_tokens/stream`，默认上限 64000。`toWireSystem` 仍将系统块单列，非末块加换行。CLI 未直接输入中途 `system/developer`；插件沿用共享 IR 的内联提示规则，由单测验证，不能视为 CLI 实抓。
- 用仓库 `capture_client/hello.rs` 解码同连接 ClientHello。相对 Node 24.21.0，52 个套件、12 个扩展及顺序、组、密钥共享（4588、29）、签名算法、无 padding、ALPN `http/1.1`、JA3 `d67b094811e5145139d7cea5f014309f` 与 JA4 `t13d5212h1_b262b3658495_8e6e362c5eac` 均一致。新解码器多输出共享长度、压缩和 PSK 模式等信息，不代表传输身份改变；shape 仅更新来源，revision 仍为 1。

## B · 并行与连续工具调用

`command-code-tools.json` 记录三次主请求（历史长度 1、3、5），`x-session-id` 与 `threadId` 相等且保持不变。mock 首轮返回两个 `read_file`，下一轮再读同一测试文件，最后返回文本。真实 CLI 首轮回传两份带行号的内容，再读返回文件未变提示。并行结果在**同一条** `role: tool` 消息内，`toolCallId` 顺序和名称与调用对应；插件合并连续工具结果，不跨其他消息。

标准工具数由旧样本 13 变为 15，字段仍为 `name/description/input_schema`；夹具仅保留工具名和去掉描述的读取 schema。插件投影调用方工具，不注入 CLI 工具或 `tool_choice/parallel_tool_calls`。两轮分别注入合成的 Anthropic 签名、OpenAI `reasoningEncryptedContent`，后续请求均只回放 `reasoning.text`，与两版 `toWireMessages` 一致。

## C · 回退、分叉与恢复

`command-code-branches.json` 将线程按首次出现编号，不保留 UUID。两组都在真实 CLI 执行：

- 交互输入 First、Second，执行 `/rewind`，选第二个检查点和 Conversation only。CLI 恢复待编辑输入，改成 AlternateSecond 后提交。线程序列为 0、0、0；保留 First 和回复，旧 Second 及回复不再发送。未执行文件回滚。
- `-p A` 后用原会话 `--resume <id> --fork-session -p B`，再 `--resume <id> -p C`。线程序列为 0、1、0；子会话继承 A 和回复，原会话续接不包含 B。父子关系由操作与历史验证，主请求无显式父 ID。

CLI 恢复原会话与宿主跨连接 A→B→A 不同。宿主选择历史并提供轨迹元数据；插件在 epoch 0 保持原 `native_session_id(session_affinity)`，epoch ≥ 1 优先映射 `execution_session_id`，不直接发宿主 UUID。缺少执行身份时保留旧宿主回退。该切换由插件单测模拟，不是 CLI 的账号切换抓包。
