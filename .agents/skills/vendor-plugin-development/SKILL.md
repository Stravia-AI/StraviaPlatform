---
name: vendor-plugin-development
description: 新建、开发、扩展、重构 Stravia Vendor Wasm 插件（stravia-vendor-*），或为专属插件对齐官方 CLI 新版本、隔离抓包（TLS ClientHello / HTTP / WebSocket）、更新 egress shape／捕获夹具、排查上游门控与协议漂移时使用。
---

# Stravia Vendor Wasm 插件开发与对齐规范

本 skill 规范基于 `antigravity`、`codex`、`claudecode`、`kiro` 等专属插件与宿主彻底解耦后的架构沉淀。运行时契约细节以 `docs/design/vendor-plugins.md` 为准，本文件不重复其正文。

- **新建、扩展或重构插件**：按以下红线与第 1–5 节执行；按具体能力查阅 [`references/patterns.md`](references/patterns.md)。
- **对齐官方 CLI 新版本、隔离抓包或排查上游门控／协议漂移**：先按 [`references/cli-alignment.md`](references/cli-alignment.md) 完成取证、隔离抓包与形态同步，再回到本文件第 5 节执行统一构建、验收与清理。

## 核心架构红线（所有步骤必守）

- **核心与宿主零耦合**：插件专属逻辑、Egress Shape、配置校验/升级、厂商 Thinking 开关、错误细化与图标全部内聚在插件 crate（或跨插件共享的 `stravia-vendor-common`）。`stravia-core`、`stravia-vendor-platform`、WebUI 中绝不新增按具体 `vendor_id`、私有协议名或插件特例分支的硬编码；确需跨所有插件的通用机制，必须通过 `stravia-vendor-sdk` 的描述性能力字段（`#[serde(default)]` 非破坏性扩展）表达。
- **Wasm 产物轻量化与纯客体边界**：插件依赖 `stravia-vendor-sdk`、`stravia-vendor-common` 与 `stravia-protocol-contract`（仅纯 DTO），通过宿主 WIT 接口 `stravia:codec@1.0.0` 与 `stravia:platform@2.0.0` 调用标准协议编解码与通用平台原语。插件正常依赖中不引入 `stravia-protocol-codec`、`stravia-runtime-contract` 或重型 `regex` crate（模式匹配用零依赖手工 ASCII 扫描；随机熵用 `uuid`）。
- **事实优先，拒绝伪造与静默降级**：缺字段、未知单位、不支持的能力或鉴权语义不明的探针一律显式报错或返回 `Unsupported`，绝不伪造零额度、空参数、成功连接检查或把账号发现失败伪装成目录成功；出站 wire 适配只作用于请求副本，绝不污染 canonical 对话历史。
- **不留兼容垫片**：升级插件协议、状态格式或配置字段时，按 `DataCompatibility` 声明升级或走 `ConfigValidation(Standard)` 幂等归一化，清理废弃路径。

---

## 1. 建立 Crate 骨架与构建注册

参照现有专属插件布局建立 `backend/crates/stravia-vendor-<name>/`：

1. **`Cargo.toml`**：
   - 继承 workspace 元数据，专属插件许可证指向 `license-file = "../../../LICENSE-PLUGINS"`，`publish = false`。
   - `[lib]` 声明 `crate-type = ["cdylib", "rlib"]`（`cdylib` 产 Wasm Component，`rlib` 供原生单测与契约测试）。
   - `serde_json` 启用 `features = ["arbitrary_precision"]` 以保真上游大整数与小数。
   - `[build-dependencies]` 仅放 `serde` / `serde_json`；`[dev-dependencies]` 放 `stravia-vendor-runtime`、`stravia-runtime-contract` 等用于离线 Wasm 契约测试。
2. **多语言构建脚本**：
   - `build.rs` 复用 `#[path = "../stravia-vendor-sdk/build-support/messages.rs"] mod messages;` 并在 `main()` 调用 `messages::generate()`。
   - 维护 `messages/en-US.json`（必填规范默认文案）与 `messages/zh-CN.json`（同步维护中文），`src/lib.rs` 通过 `mod messages { include!(concat!(env!("OUT_DIR"), "/messages.rs")); }` 引入。所有面向管理界面的字段名、说明与校验报错均使用生成的 `LocalizedText`，不翻译原始上游错误。
3. **资产自持**：
   - 图标 SVG 放在 `src/assets/<name>.svg`，以 `include_str!` 嵌入描述符 `icon_svg`（不得反向引用 `frontend/` 以外的共享宿主文件，严禁在 `stravia-core` 硬编码图标路径）。
   - 若需定制客户端传输指纹，将脱敏后的 `egress-shape*.json` 放在插件 crate 根目录，以 `include_str!` 嵌入 `VendorDescriptor.egress_shapes`。
4. **Workspace 与构建清单注册**：
   - 将新 crate 加入根 `Cargo.toml` 的 `[workspace].members`。
   - 在 `backend/vendor-plugins.toml` 追加 `[[plugins]]` 条目（`vendor_id`、`package`；专属插件不设 `bundled = true`）。

完成条件：crate 目录、`Cargo.toml`、`build.rs`、双语 `messages/*.json`、`backend/vendor-plugins.toml` 与根 `Cargo.toml` 就位，`cargo check --locked -p stravia-vendor-<name>` 编译通过。

---

## 2. 设计 `VendorDescriptor` 与能力契约

在 `descriptor()`（或独立 `src/descriptor.rs`）精确声明插件身份与边界；runtime 准入校验规则见 `backend/crates/stravia-vendor-runtime/src/descriptor_validation.rs`。

- **身份与类型**：
  - 专属插件一律 `kind: VendorKind::Dedicated`，且 `providers` **恰有 1 项**、`provider.provider_id == descriptor.vendor_id`。
  - `version` 使用 `env!("CARGO_PKG_VERSION")`；`canonical_format_version` 使用 `CANONICAL_FORMAT_VERSION`。
  - 若与 Models.dev 品牌同源（如 `openai-codex` 对应 `openai`），显式设置 `catalog_id: Some("...")`，否则 `None`；`provider_id` 与 `catalog_id` 职责分离。
- **Channel 与 Capability 精确匹配**：
  - 按真实登录方式或认证域拆分 `channels`（如 `kiro` 拆 `oauth`/`github`/`builder-id`/`identity-center`）。
  - `ProviderDescriptor.capabilities` 必须与各 channel 能力准确对应；仅声明已真实实现的操作（`Infer` / `Compact` / `Search` / `MediaImage` / `AuthOauth` / `ModelDiscovery` / `Allowance` / `ConfigValidation`）。
  - 固定协议且无运行时选择副作用的 channel 声明 `static_protocol: Some(StaticProtocol::Fixed(...))` 让宿主短路；多协议或按 channel 分流的保持 `None` 并在 `select_protocol` 返回。
  - `client_header_names` 默认留空；仅在确需透传特定非敏感客户端头时声明精确小写头名（无通配符）。
- **表单、配置生成与网络授权**：
  - 秘密凭据与普通选项通过 `ConfigField.secret` 严格分离；条件显隐用 `visible_when`（可引用字段或 `$protocol`）。
  - 需要平台任务模型生成配置组时，在 `ConfigGroup.generator` 声明 `prompt`、`placeholders`、`ignore_ui_locale` 与 `style_hints`，并声明 `Capability::ConfigValidation` 承接校验与回退（详模式见 [`references/patterns.md`](references/patterns.md)）。
  - `NetworkDeclaration` 仅声明实际访问的 `extra_origins` 与 `field_origins`（精确 scheme/host/port 或全匹配正则）；不把未使用的域名放入白名单。
  - 仅在需要宿主工具循环拦截不可执行原生工具并回传错误反馈时设置 `supports_tool_feedback: true`（参照 `antigravity`）。

完成条件：描述符字段全部有实际代码路径支撑；无多余 origin、无未实现 capability、所有文案走双语 `messages::*`。

---

## 3. 实现 `VendorGuest` 入口与业务操作

在 `src/lib.rs` 实现 `VendorGuest`（并以 `#[cfg(target_arch = "wasm32")] stravia_vendor_sdk::export_vendor!(...);` 导出；将核心分派函数暴露为普通 Rust 函数以便原生单元测试直接调用）：

1. **路由守卫**：`check_connection`、`select_protocol`、`execute` 入口第一时间校验 `provider.provider_id`、`channel == provider.channel` 与 `input.operation() == operation`，不匹配直接返回 `ErrorKind::Unsupported` / `ErrorKind::Invalid`。
2. **`check_connection`（必需）**：
   - 执行**只读、无副作用**探测（绝不触发模型生成、onboarding、写私有状态或消费额度）。
   - 按实际证明范围返回 `Endpoint`、`Credentials` 或 `EndpointAndCredentials`；若上游无安全只读探针，显式返回 `ErrorKind::Unsupported`。
3. **`select_protocol`**：纯函数，禁止网络、状态读写与事件发射。
4. **`execute` 能力分派**（按所声明 capability 实现；具体实现范式见 [`references/patterns.md`](references/patterns.md)）：
   - **`Auth`**：按 `AuthFlow` 实现 `Start` / `Exchange` / `ManualInput` / `Poll` / `Refresh`；仅永久 OAuth 拒绝或 401 归为 `ErrorKind::Auth`，瞬态错误保留 `Upstream` 事实；刷新未返回新 `refresh_token` 时保留旧值。
   - **`ConfigValidation`**：完整处理 `ConfigValidationMode::{Standard, GeneratedGroup, FallbackGroup}`（归一化旧配置、校验生成项、提供确定性本地回退）。
   - **`Discover`**：返回账号真实可用模型，保留原始 ID、context/output limit、`reasoning_efforts` 与能力元数据；调用 `stravia_vendor_common::thinking::source_metadata` 归一化原始行元数据。
   - **`Infer` / `Compact` / `Search` / `MediaImage`**：
     - 仅在真正发出上游请求前调用 `host.emit_started()`；流式响应逐帧发射 `AiStreamDelta`，完成前发射准确 usage 与终态，不伪造响应 ID 或用量。
     - 标准协议优先通过 `stravia_vendor_sdk::codec`（经 `stravia_vendor_common::common` 封装）编解码；私有协议（Protobuf / AWS EventStream / NDJSON / 定制封装）拆独立 `request.rs` / `wire.rs` / `stream.rs` 模块实现。
     - 需要原生测试跑通 `stravia_vendor_sdk::{codec, platform}` 时，在测试调用路径入口调用 `stravia_vendor_common::ensure_native_platform()`。
   - **`Allowance`**：仅上报上游明确返回的额度窗口、单位、精度与 `resets_at`；一次性重置权益必须校验 fresh 证据与幂等请求 ID，绝不从普通窗口推算。

完成条件：`VendorGuest` 四个方法均覆盖所有已声明 channel 与 capability；未声明操作稳定返回 `ErrorKind::Unsupported`。

---

## 4. 受控出站网络、状态与错误分类

具体代码模式（HTTP/WS 构造、CAS 循环、Journal、错误分类表）见 [`references/patterns.md`](references/patterns.md)，开发时统一遵循：

- **有序请求头与传输选项**：用 `stravia_vendor_sdk::net::{Fields, Options, Request}` 显式构造头序与编码；引用自身声明的 shape 使用 `options.shape("plugin:<local-name>")`（内置通用 shape 用裸名，如 `"builtin"` 之外按需选用 `docs/design/vendor-plugins.md` 规范）；读取响应体始终加字节上限（`read_http_body(&response, MAX_*_BODY)`）。
- **状态与会话隔离**：
  - 连接级持久数据（设备注册、项目 ID、动态后端路由）用 `Scope::Provider`；会话级上下文（trajectory/thread/prompt ID、单调步数、历史锚点）用 `Scope::Conversation`。
  - 每次更新走 `load() → 计算 → compare_exchange(snapshot.revision, ...)` 循环处理 `Conflict`；禁止用客户端 header 或请求参数覆盖宿主证明的会话/轮次身份。
  - 状态结构发生不兼容变更时递增 `DataCompatibility` 对应格式版本号。
- **精准错误分类**：
  - 通用 HTTP/OAuth 错误复用 `stravia_vendor_common::common::{upstream_error, oauth_token_error}`；Anthropic 体系使用 `anthropic_upstream_error` 与 `classify_anthropic_error`；账号封禁/验证门控通过 `AccountHoldSignal` 上报。
  - 区分 `QuotaExceeded`、`RateLimitError`（带 `retry_after`）、`Auth`、`ContinuationNotFound`/`ContinuationUnavailable`、`ProtectedReasoningRejected` 与 `VendorInvalidRequest`；绝不把通用 404/429 误判为续接失效或凭据失效。

完成条件：所有外部 I/O 走 `stravia_vendor_sdk::net` 且带正文上限；所有状态写回走 CAS；错误分类保留上游状态码与重试事实且不泄露凭据。

---

## 5. 构建、四级验证与收尾

修改完成后按以下顺序执行实际验证，确认每步运行用例数均大于 0：

1. **构建自包含 Wasm Component**（验证 `wasm32-wasip2` 目标无原生专属依赖泄漏）：
   ```bash
   task build:vendors:all
   ```
   `--only=<vendor-id>` 只更新 `target/vendor-plugins-selected/`，不会刷新第 3 步读取的 `target/vendor-plugins-all/manifest.json`，不能代替全量构建。
2. **原生单元测试**（覆盖协议编码、流解码、Thinking 映射、认证校验、配置校验/升级、额度解析与错误分类）：
   ```bash
   cargo test --locked -p stravia-vendor-<name> --lib
   ```
3. **离线真实 Wasm 契约测试**（在 `tests/contract.rs` 通过 `VendorRuntime` 加载 `target/vendor-plugins-all/` 中的实际 `.wasm`，用本地 mock `HostServices` 验证真实 WIT 边界、描述符准入、HTTP/WS 线缆、状态 CAS 与流解码）：
   ```bash
   cargo test --locked -p stravia-vendor-<name> --test contract -- --ignored
   ```
4. **宿主端集成与静态检查**：
   - 如新增或调整 `egress-shape*.json` 或传输层行为：运行 `stravia-tools verify-egress-shape` 离线核对，并运行宿主 shape 与真实 Wasm 验收测试（注意验收模块通过 `#[path = ...]` 挂在 `gateway::vendor_auxiliary_tests` 下，须按挂载模块名或具体测试名过滤，避免按文件名过滤跑出 0 用例）：
     ```bash
     cargo test --locked -p stravia-core --lib plugin::network::shape::tests
     cargo test --locked -p stravia-core --lib <transport-or-acceptance-filter>
     ```
   - 如触及 WIT 或 SDK：运行 `cargo run --locked --no-default-features -p stravia-devtools --bin stravia-wit-compat -- check`。
   - 静态质量：`cargo clippy --locked -p stravia-vendor-<name> --all-targets -- -D warnings` 与 `cargo fmt --check`。
5. **文档、清理与密钥扫描**：
   - 同步更新 `docs/design/vendor-plugins.md` 的专属接入边界章节（若有新专属插件或行为变更）；若含抓包证据，补充 `docs/research/<name>.md`。
   - 删除 `/tmp/<vendor>-align-*` 与工作区内任何临时捕获目录；扫描全部新增/修改文件，确认无 OAuth token、refresh token、JWT、cookie、account ID、私钥或生产连接串残留。未经明确授权不执行 `git commit` 或 `git push`。

完成条件：Wasm 构建成功、原生单测与真实 Wasm 契约测试均实际执行并通过、Clippy `-D warnings` 与 `fmt` 零报错、无核心硬编码侵入、临时目录已清且密钥扫描零命中。

---

## 实现与范本入口

按开发需求直接查阅仓库权威范本（而非凭记忆复写）：

| 主题 | 仓库入口 |
|---|---|
| 运行时与安全契约总纲 | `docs/design/vendor-plugins.md` |
| SDK 公开接口与描述符校验 | `backend/crates/stravia-vendor-sdk/src/{lib.rs,descriptor.rs,guest.rs,net/,state.rs}`、`backend/crates/stravia-vendor-runtime/src/descriptor_validation.rs` |
| 跨插件共享工具（Codec / Thinking / Gemini / 错误） | `backend/crates/stravia-vendor-common/src/` |
| 构建清单与构建器 | `backend/vendor-plugins.toml`、`backend/crates/stravia-devtools/src/bin/build_vendors.rs` |
| 抓包、离线形态校验 CLI 与夹具／宿主验收入口 | `backend/crates/stravia-devtools/src/{capture_client/,verify_egress_shape.rs}`、`backend/crates/stravia-vendor-<crate>/tests/{fixtures/,gateway/}`、`backend/tests/vendor-acceptance/`、`backend/crates/stravia-core/src/plugin/network/shape/tests.rs` |
| 全能力参考（配置生成/校验/升级、工具反馈、搜索、生图、状态） | `backend/crates/stravia-vendor-antigravity/` |
| HTTP+WebSocket 双栈、Responses 续接、Compact、一次性额度重置 | `backend/crates/stravia-vendor-codex/` |
| 多通道 Device Auth、私有二进制流（EventStream）、干净轻量骨架 | `backend/crates/stravia-vendor-kiro/` |
| Anthropic Messages、线程续接、工具名隔离、Subscription 额度 | `backend/crates/stravia-vendor-claudecode/` |
| 按能力细化的实现模式参考 | [`references/patterns.md`](references/patterns.md) |
| 官方 CLI 抓包与版本对齐流程 | [`references/cli-alignment.md`](references/cli-alignment.md) |
