# Vendor 插件能力实现模式参考

本文件为 [`SKILL.md`](../SKILL.md) 的按需参考，沉淀自 `antigravity`、`codex`、`claudecode`、`kiro` 的现行实现。仅在实现对应能力分支时查阅。

---

## 1. `ConfigValidation` 三模式（归一化、生成校验、本地回退）

参考：`backend/crates/stravia-vendor-antigravity/src/acp_config.rs` 与 `src/lib.rs`。

当插件需要自动填充/升级存量配置，或搭配 `ConfigGroupGenerator` 让平台任务模型生成表单值时，声明 `Capability::ConfigValidation` 并按 `request.mode` 分派：

```rust
match &request.mode {
    ConfigValidationMode::Standard => {
        // 1) 在保存前与宿主启动期（upgrade_installed_provider_configurations）被幂等调用。
        // 2) 检查存量/草稿 options：若需要补全缺失默认值或升级旧版格式，填入 `normalized_options: Some(...)`。
        // 3) 若已是合法自定义值，保持原样返回 `normalized_options: None`（确保启动升级幂等，避免重复写库）。
        // 4) 发现非法配置返回 `issues`（每条 issue 含稳定 `code`、关联 `field` 与双语 `LocalizedText`）。
    }
    ConfigValidationMode::GeneratedGroup { group_id } => {
        // 校验平台任务模型针对 `group_id` 生成的候选值：
        // - 合法：返回空 `issues`。
        // - 不合法：返回具体 `issues`（code 如 "invalid_generated_config"），触发宿主重试；
        //   同时可附带 `fallback_options: Some(...)` 供宿主在重试耗尽时兜底。
    }
    ConfigValidationMode::FallbackGroup { group_id } => {
        // 当平台任务模型失败或校验耗尽时，由宿主显式请求插件提供确定性/本地随机化的合法回退值。
        // 返回 `fallback_options: Some(values)`（必须保证自身能通过 GeneratedGroup 校验）。
    }
}
```

关键约束：
- `ConfigGroupGenerator` 可设 `ignore_ui_locale: true`（强制生成英文配置不受界面语言影响）与 `style_hints: Vec<String>`（宿主随机挑选防生成同质化，提示词中可用 `{{style_hint}}` 占位）。
- 校验器在 Wasm 中零 `regex` 依赖实现：手写 ASCII 词边界扫描、字符范围检查与长度限制；随机模板熵用 `uuid::Uuid::new_v4()`。
- 单测必须覆盖：(a) 全部本地模板 100% 通过校验；(b) 非法输入被准确拒绝；(c) `Standard` 升级旧值且保留合法自定义值（幂等）。

---

## 2. 认证（OAuth / Device Flow）与凭据刷新

按上游协议选择对应模式：

| 模式 | 参考插件 | `AuthDescriptor` 关键配置 |
|---|---|---|
| Loopback 回调 + 手动回退粘贴 URL | `codex`、`claudecode` | `flow: AuthorizationCode`，配 `callback: Some(AuthCallback { port: Fixed { primary, fallback }, manual_redirect_uri, ... })` 与 `manual_input: Some(CallbackUrl)` |
| 纯手动授权码（无 loopback 监听） | `antigravity` | `flow: AuthorizationCode`，`callback: None`，`manual_input: Some(Text { secret: true })` |
| 多通道 OAuth + Device Flow | `kiro` | 按通道分别声明 `AuthorizationCode` 或 `DeviceCode`，设备授权通过 `Poll` 返回 `Pending { retry_after_seconds }` 或 `Credentials` |

实现不变量：
- `AuthStep::Start` 如需保存 PKCE `code_verifier` / `state` / `redirect_uri`，写入 `host.write_private_state(...)`（临时绑定到当前认证会话）。
- `AuthStep::Exchange` / `ManualInput` 校验回调参数后再发 token 交换请求；token 响应缺失或畸形 JSON 一律归类为非撤销性错误，**仅** 401 或明确 OAuth 永久错误（`invalid_grant` / `invalid_client` / `unauthorized_client` / `access_denied` / `invalid_scope`）映射为 `ErrorKind::Auth`（复用 `common::oauth_token_error`）。
- `AuthStep::Refresh`：若上游响应未携带新的非空 `refresh_token`，保留入参中的旧 `refresh_token`；不清空既有账号身份（`subject_id` / `account_label` / `resource_url`）。

---

## 3. 推理编排、流解码、工具隔离与 Thinking 映射

### 3.1 标准协议 vs 私有协议

- **标准协议（OpenAI-compatible / Open Responses / Anthropic Messages / Google Gemini）**：
  - 通过 `stravia_vendor_common::common` 调用宿主 `stravia:codec@1.0.0` 进行请求编码与 SSE/JSON 流解码。
  - 在原生单测进入编解码或平台辅助前，调用 `stravia_vendor_common::ensure_native_platform()` 注册原生后端。
  - 厂商级 OpenAI-compatible 思考开关与 Gemini 导入工具历史适配调用 `stravia_vendor_common::{thinking, gemini}`；Anthropic 思考评估与整段归一化调用 `stravia_vendor_sdk::platform::{evaluate_anthropic_thinking, normalize_anthropic_thinking, apply_anthropic_egress_metadata}`。
- **私有协议（如 Kiro EventStream、Devin Connect-RPC/Protobuf、Antigravity CCPA/AICode 包装、Command Code NDJSON）**：
  - 拆分独立模块：`request.rs`（canonical `AiRequest` → 上游请求体正向投影）、`stream.rs`（增量解析字节流 → 发射 `AiStreamDelta`）、`transport.rs`（头序、Egress Shape 与连接执行）。
  - 上游不支持的请求控制参数直接省略，不伪造；不得递归删除业务 `metadata`、工具 `parameters` JSON Schema 或工具调用参数内部键。

### 3.2 续接、WebSocket 与提交边界

- 仅当所有出站前置检查通过（包括续接可用性检查）后才调用 `host.emit_started()`。
- 若请求携带上游续接引用但当前传输模式无法承载（如 Codex HTTP-only 遇到 `previous_response_id` 增量输入），在发出请求前返回 `ErrorKind::ContinuationUnavailable`，让宿主在提交输出前执行完整历史恢复。
- 上游明确报告续接 ID 过期/不存在（且发生在输出提交前）时返回 `ErrorKind::ContinuationNotFound`；通用 `404 not_found` 不归为此类。

### 3.3 工具名隔离与 `supports_tool_feedback`

- **工具名隔离**（参照 `claudecode` / `antigravity`）：上游保留内置工具名或要求前缀时，出站对调用方工具声明与历史调用/结果双向映射（注意长度上限如 64 字符的无损映射与同名碰撞恢复），回传客户端的 `AiStreamDelta` 必须还原原始调用方工具名。
- **不可执行原生工具反馈**（参照 `antigravity`）：描述符设 `supports_tool_feedback: true`；运行时从 `provider.operation_metadata.get("tool_feedback_alias")` 读取宿主协商的私有别名，遇到非法原生调用时以该别名保留原 `call_id` 发射工具调用并在参数内给出错误提示，不把原生调用伪装成客户端工具。

---

## 4. 受控网络（`stravia_vendor_sdk::net`）与 Egress Shape

```rust
let mut options = Options::new();
options.shape("plugin:<local-name>").expect("declared shape");
options
    .response_decoding(&[Coding::Gzip, Coding::Deflate, Coding::Br, Coding::Zstd])
    .expect("valid response codings");
// HTTP/2 或 HTTP/1.1 按实抓显式指定：options.http_version(HttpVersion::Http2)
```

- **有序头**：`Fields` 保留插入顺序、大小写与重复项；不依赖 `HashMap`/`BTreeMap` 排序导致线缆头序漂移。需要宿主按连接/正文填充的槽位（`Host`、`Content-Length`、WS 握手头）使用 `Fields` 对应 slot API，不手写冲突分帧头。
- **正文上限**：所有非流式响应体通过 `read_http_body(&response, MAX_*_BODY)` 读取（典型上限：错误体 256 KiB、模型目录 4 MiB、额度 256 KiB–1 MiB）。
- **Egress Shape 修订纪律**：`egress-shape*.json` 中 TLS/H2/WS 线缆字节变更必须递增 `revision`；仅更新采集来源元数据时保持 `revision` 不变。

---

## 5. 状态持久化（`stravia_vendor_sdk::state`）与会话身份

- **Provider 级状态**（`Scope::Provider`）：存账号绑定元数据、动态端点切换（如 `usesGcpTos`）、冷却时间戳；跨会话共享，受当前连接与组件代际隔离。
- **Conversation 级状态**（`Scope::Conversation`）：存上游 `trajectory_id` / `cascade_id` / `thread_id` / `prompt_id`、单调请求计数与历史锚点。
- **CAS 更新模板**：

```rust
let cell = stravia_vendor_sdk::state::open(Scope::Conversation, "my-vendor-state-v1")
    .map_err(PluginError::from)?;
loop {
    let snapshot = cell.load().map_err(PluginError::from)?;
    let next_bytes = compute_next(snapshot.payload.as_deref())?;
    match cell.compare_exchange(snapshot.revision, Some(&next_bytes)) {
        Ok(()) => break,
        Err(stravia_vendor_sdk::state::Error::Conflict) => continue,
        Err(err) => return Err(err.into()),
    }
}
```

- **大历史增量与分叉**（参照 `codex/src/lite_history.rs`、`antigravity/src/lifecycle.rs`）：需要记录不可变历史前缀或检测 checkpoint 回滚/分叉时，使用 `state::journal` 配合宿主提供的可信 `operation_metadata` 边界证明；遇到缺失、跨 Provider 或篡改证据时回退到安全全量/新 trajectory，绝不按重复文本猜测偏移。

---

## 6. 离线真实 Wasm 契约测试骨架

参考：`backend/crates/stravia-vendor-kiro/tests/contract.rs`、`backend/crates/stravia-vendor-antigravity/tests/contract.rs`。

1. 通过 `target/vendor-plugins-all/manifest.json` 按 `vendor_id` 定位编译好的 `.wasm`（支持环境变量覆盖路径），测试标记 `#[ignore = "requires task build:vendors:all"]`。
2. 用 `VendorRuntime::new(...)` 加载实际组件字节，断言 `validate_descriptor` 通过且 `descriptor()` 符合预期（`vendor_id`、`kind`、`channels`、`capabilities`、`egress_shapes`、`network`）。
3. 实现内存版 `HostServices`（记录出站 `HttpRequest` 方法、URL、完整有序头与正文，返回构造好的 `HostHttpResponse` / SSE / 二进制流，提供内存 state cell），逐一验证：
   - 认证流程（Start → Exchange / Poll / Refresh）与错误分类；
   - `check_connection` 只读探针及验证级别；
   - 模型发现与元数据字段；
   - 推理端到端线缆（请求头序、请求体投影、流事件解码、`AiStreamDelta` 顺序与终态）；
   - `ConfigValidation` 三模式与状态 CAS 跨调用持久化。
4. 涉及真实 TLS/HTTP 线缆与宿主 Egress Shape 联合校验时，在插件的 `tests/gateway/shape.rs` 编写本地 loopback 验收，抓包放同插件的 `tests/fixtures/`，通过 `backend/tests/vendor-acceptance/` 共享宿主测试入口挂载。
