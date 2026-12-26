# OpenAI Codex CLI 0.180.0 对齐记录

2026-12-26 查询 [GitHub releases/latest](https://api.github.com/repos/openai/codex/releases/latest)，稳定版仍为 [rust-v0.180.0](https://github.com/openai/codex/releases/tag/rust-v0.180.0)，发布于 2026-12-23 01:47:07 UTC。未采用 alpha。官方 [Linux x86_64 musl 包](https://github.com/openai/codex/releases/download/rust-v0.180.0/codex-x86_64-unknown-linux-musl.tar.gz) 的 SHA-256 与 release 的 digest 一致：`5e71d014a798f154f0bf569f7b3b580b6506ddc3981fadbe8c7947c9bb8ea008`，解包后 `--version` 为 `codex-cli 0.180.0`。

[0.172 调研](codex-cli-0-172-alignment.md) 是历史记录。本次以插件代码和旧夹具的 `0.177.3` 为基线，逐文件对比[两个 tag](https://github.com/openai/codex/compare/rust-v0.177.3...rust-v0.180.0) 的源码归档。以下上游路径均相对 `codex-rs/`。

## 版本差异和插件取舍

- `core/src/responses_metadata.rs`、`core/src/client.rs`：本次新增的 `client_metadata.originator` 由客户端提供。插件的 `NativeSession` 复用现有 `ORIGINATOR`，与 HTTP、WS 头一致，不接受请求方覆盖。UA、`version` 与模型查询的 `client_version` 统一升至 `0.180.0`。实抓 TUI 报告 `NixOS 26.5.0; x86_64` 和 `xterm-256color`，Wasm 仍用 `Linux Unknown; x86_64` 和 `unknown`，不写入采集机环境。
- `core/src/session/turn.rs`：内部生成请求的正文 `x-codex-turn-metadata` 可比同名头多 `sampling_request_id` 和 `predecessor_response_ids`。前者实测为每个采样步骤独立的 UUIDv4，**不是会话标识**；后者在工具回传时指向同轮上一个响应，普通跨轮 WS 续接即使有 `previous_response_id` 也可为空。`ws_request_header_oai_client_session` 只在有对应来源的 WS 请求中加入。本次宿主没有提供可证明的跨重试采样步骤、因果前驱或原始提交者会话，插件不伪造这些可选字段，也不从客户端透传。若要补齐，需要先扩展宿主契约。
- `core/src/tools/spec_plan.rs` 调整 MCP 资源命名空间与延迟工具选择；不代表网关应自行注册这些工具。`codex-api/src/common.rs` 新增完成事件的 `interrupted` 与 `engine_timing` 信息，未据此增加请求字段。`core/src/compact_remote_v2_attempt.rs` 仍追加 `CompactionTrigger`；`backend-client/src/client/rate_limit_resets.rs` 两版无差异，兑换仍使用 `redeem_request_id` 和可选的 `credit_id`。插件保留流式压缩、`available_count` 和个人账户权益校验；未实兑、未请求真实压缩。`ext/image-generation/src/tool.rs` 的路径和统计变化不要求更换图像请求格式。
- `model-provider/src/{provider,models_endpoint}.rs` 收紧自定义网关凭据转发。这里只模拟默认工作区的 `accounts/check`（按官方 `app-server/tests/common/auth_fixtures.rs` 返回 `NO_CONSTRAINT`），不推断其他工作区可达性，不改变网络授权或账号路由。两版 `models-manager/models.json` 均为 15 个模型、14 个声明 Lite。模型发现实抓 `GET /backend-api/codex/models?client_version=0.180.0`，头序为 `version → Authorization → chatgpt-account-id → originator → User-Agent → Accept → Accept-Encoding → Host`。返回的是本地目录，不代表账号实际可用模型。

## 隔离实抓

Linux user、mount、network namespace 内仅启用 loopback，独立 hosts 与 CA bundle，隐藏 nscd，使用空工作区、独立 HOME、CODEX_HOME、XDG 和合成测试身份。关闭分析和更新检查，沙箱只读；不接触真实凭据或推理服务。Python TLS 服务在同一 socket 上先窥读 ClientHello，再完成 TLS 验证下的 HTTP/1.1 或 WS 通信，复用仓库 `capture_client/hello.rs` 解码。原始 TLS 和临时环境不入库。[夹具](../../backend/crates/stravia-vendor-codex/tests/fixtures/) 仅保存脱敏头、TLS 结构、正文投影及等值关系；整数是单份样本内的符号编号，不是原始 ID。

### A：启动和单轮

`codex-{http,ws}{,.repeat}.json` 分别来自两次独立 PTY TUI 启动，模型为 `gpt-6.3-astra`。本地服务接受 WS 或返回 426 触发 HTTP 回退。HTTP 为 Zstd 压缩、`Content-Length` 定长的 POST，响应为 SSE；WS 为 Upgrade 后发送 `response.create` 文本帧，先预热再生成。两栈的 beta 为 `remote_compaction_v2`，WS 另带 `responses_websockets=2026-02-06`。头序和排除字段未见版本变化。注意 CLI 发送 `x-codex-exclude: tools,usage.attribution`，插件刻意只排除 `usage.attribution`：共享 Open Responses 解码器仍需响应里的 `tools` 校验并保留声明。两个 ClientHello 均无 ALPN，未观察到 H2。

| 传输 | JA4 | 两次采集与基线比较 |
| --- | --- | --- |
| OpenSSL HTTP | `t13d301100_1d37bd780c83_8e6e362c5eac` | 解码字段相同，JA3 MD5 `0b85eb0d4981e69064e40753e4f0ac5f` |
| rustls WS | `t13d101000_61a7ad8aa9b6_0d308c48d2a3` | 扩展随机排列，JA3 随之变化；按扩展类型排序后详情相同 |

密码套件、组、签名算法、key share 组、padding 均未发现身份差异，两份 shape 只更新 `source`，`revision` 仍为 1。默认 Lite 使用 HTTP 专用头或 WS 虚拟头，不带顶层 `tools`，`parallel_tool_calls=false`。另将 mock 目录的 `use_responses_lite` 设为 false 取得标准模式对照：有顶层 `tools` 且并行开关为 true。插件按[既有设计](../design/vendor-plugins.md)保持标准模式，不强制开启 Lite。

### B：并行和连续工具调用

官方二进制 `app-server` 通过 stdio 启动线程，先完成 ALPHA，再提交 BRAVO。mock 在同一响应返回两个只读 `list_agent_models` 调用，再返回一个；三次输出均包含测试目录中的模型。`codex-standard-{http,ws}-turns.json` 记录标准模式结果，默认 Lite 另跑同一序列。响应、推理密文和调用标识由 mock 合成，历史投影来自实际 CLI。

- 同轮 `turn_id` 不变，`session_id`、`thread_id`、`x-client-request-id` 与 `prompt_cache_key` 相同。HTTP 无 `previous_response_id`，先见调用输出 1、2，再见 1、2、3，均带原合成推理密文。
- WS 续接最近完成的响应，先仅发输出 1、2，再仅发 3，不重复密文。对应 `call_id` 均匹配。两栈都请求 `reasoning.encrypted_content`。插件的回归测试使用样本的输出关联构造合成历史，验证出站保留调用标识和传输差异。

### C：回退、分支和恢复

使用该版本 `app-server-protocol/src/protocol/v2/thread.rs` 提供的 `thread/revert`（`beforeTurnId` 指向 BRAVO），而非假定存在 `thread/rollback` 或 `/undo`。重发 CHARLIE 时仍用原线程和缓存键，换新轮次，`cold_resume` 只保留 ALPHA，不见 BRAVO 或其工具输出。`thread/fork` 后提交 DELTA，`warm_fork` 带 ALPHA、CHARLIE，线程和缓存键一起更换。两次操作后 WS 都先重新预热，不续接被裁剪的响应。随后 `thread/resume` 原线程提交 ECHO：HTTP 带 ALPHA、CHARLIE、ECHO，WS 续接 CHARLIE，只发 ECHO。这里恢复的是仍加载的原线程，不是重启后恢复。

插件的 `trajectory_epoch` 是宿主隔离边界，不与 CLI 的 revert 动作等同。`src/codex.rs` 保持 epoch 0 原映射，轮换种子经 UUIDv7 映射后用于线程与缓存；`src/siwc/responses.rs` 对宿主的会话亲和键或回退种子使用 UUIDv5。两者不直出宿主 UUIDv4 种子。跨供应商和账号的加密推理在 Core `model_turn/live.rs::thinking_authority` 与 `model_turn/preparer.rs` 中按供应商、通道、端点、协议及 OAuth 连接或凭据指纹等校验后再派发；这里仅核对源码，单账号 mock 不能证明跨账号回放。

`codex-siwc-http{,.repeat}.json` 是通过 `openai_base_url` 指向隔离的 `https://api.openai.com/v1` 得到的路径对照。CLI 仍带 Codex 账号和元数据，**不是独立 SIWC 登录抓包**。插件 SIWC 继续遵守独立的 Open Responses 白名单、每请求独立 ID 和 HTTP-only 约束，不复制这些订阅头。所有成功响应均来自本地 mock，不说明线上门控或额度。部署时需重建并重新导入插件 Wasm。
