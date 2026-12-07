---
status: accepted
---

# ADR-0113: 以统一 `PlatformToolActivity` IR 实时投影平台工具活动并按协议对称编解码

本决策部分修订 [ADR-0033](0033-stream-text-and-project-post-text-thinking.md) 与 [ADR-0088](0088-carry-responses-thinking-markers-in-encrypted-content.md)：平台工具对客户端的展示与历史回放不再以裸 HTML 注释字符串写入正文或思考，而是通过协议无关的统一 `PlatformToolActivity` IR 与实时增量事件驱动，再由四个协议编解码器对称投影与剥离，并移除 Anthropic 联网搜索的整轮缓冲特例。

## 背景

在透明注入场景下（联网搜索、媒体生成、内置读取与工具反馈等），平台工具在 Stravia 网关内部执行，客户端原只能见到纯文本 `<!--sh:REF-->` 标记或静默等待，导致：

- 主流 Harness 客户端（Codex、OpenCode、DeepSeek Harness、Claude Code、ZCode、Antigravity、Gemini CLI、Console Chat）看不到实时动作标题、阶段进度与脱敏结果摘要；
- Anthropic WebSearch 曾为了在轮末拼接 `server_tool_use` 而启用整轮缓冲，违背立即流式交付原则（ADR-0033）；
- 历史回放时，客户端带回的合成展示块容易混入上游上下文或被误当成真实推理/工具调用。

## 决策

1. **统一结构化 IR 与实时流增量**：在 `stravia-protocol-contract` 引入 `ContentBlock::PlatformToolActivity` 及 `AiStreamDelta::PlatformToolActivityStart` / `Progress` / `Done` 三个增量事件；平台工具侧新增 `LiveToolProgressSink`（同阶段 250ms 节流、阶段切换直通、相邻去重），在 `PlatformOnlyContinuation` 中以 `tokio::select!` 实时推送到 `ClientProjectionSession`。
2. **模型侧 `activity_title` 与三层兜底**：在 `platform_tool_display = auto` 时向平台工具 Schema 自动注入 `activity_title`（strict 模式 nullable+required，non-strict 可选，不注入到外部 MCP 工具）；执行前统一剥离该参数并按「模型标题 → 工具参数派生 → 静态标签」三层清洗兜底，拒绝控制字符、`stravia://` 内部 URI、标记注释及凭据模式，且结果摘要同样过凭据扫描。
3. **按协议对称编解码（无按客户端运行期分支）**：
   - **Open Responses**：每条活动映射为 `rs_stravia_*` reasoning item，可读行通过 `summary_text` 实时流式推送，History Marker 走 `encrypted_content`（ADR-0088），并附带 `stravia_activity` 结构化对象供 Console Chat 直接渲染卡片；入站解码丢弃 `stravia_activity`，`history_marker` 语法层剥离纯合成摘要并恢复权威历史。
   - **Anthropic Messages**：`WebSearch` / `WebFetch` 映射为 `server_tool_use`（`srvtoolu_stravia_<REF>`）与对应 `*_tool_result`（绝不生成 `mcp_tool_use`），其余平台工具映射为带可控签名 `stravia_sh:<REF>` 的 `thinking` 块；入站标记为合成块以绕过 raw passthrough 并对称还原/剥离。移除 Anthropic 联网搜索整轮缓冲特例（仅保留 `allowed_domains` 过滤所需缓冲）。
   - **OpenAI Chat Completions**：活动行实时输出到 `delta.reasoning_content` / `message.reasoning_content`，入站剥离 `[Stravia · ...]` 合成行。
   - **Google Gemini**：活动行输出为 `thought: true` part，Marker 经 `thoughtSignature` 携带 `stravia_sh:<REF>`，入站按签名对称还原/剥离。
4. **全局开关 `platform_tool_display`（`auto` | `off`）**：默认 `auto`；设为 `off` 时跳过 `activity_title` 注入、静默 `Start` / `Progress` 事件，仅在 `Done` 携带 `hidden: true` 与不可见 Marker（Responses `encrypted_content`、Anthropic/Gemini 空签名思考）以保证历史连续性。

## 后果

- 任何接入上述四种协议的客户端均可无需客户端特判地获得实时平台工具活动反馈，同时保留严格的多轮历史无损回放与凭据隔离；
- 控制台对话直接消费结构化 `stravia_activity` 元数据渲染卡片，不解析前端文本前缀；
- 新增 `PlatformToolActivity` 变体要求协议编解码器、累加器与历史解析器同步维护，由四协议对称与多 Harness 回放测试守卫。
