---
status: accepted
---

# ADR-0114: 三层标识体系、紧凑词表对齐编码与客户端友好投影标签

本决策修订或扩展 [ADR-0028](0028-persist-hidden-history-behind-markers.md)、[ADR-0033](0033-stream-text-and-project-post-text-thinking.md)、[ADR-0064](0064-bind-artifacts-to-principal-with-digest-id.md)、[ADR-0088](0088-carry-responses-thinking-markers-in-encrypted-content.md)、[ADR-0091](0091-read-paths-with-colon-selectors-and-plain-fields.md)、[ADR-0096](0096-recall-interaction-chains-through-read-paths.md) 与 [ADR-0113](0113-project-platform-tool-activity-via-unified-ir.md)：将平台标识拆分为职责正交的三层体系，消除三协议思考预览中的文本定界符，升级 OpenAI Chat 为按载体分治的友好标签与无重复 ID 闭合标签，并建立短期单向写、双向读兼容层。

## 背景

此前 Stravia 以同一套 28 位随机 `[a-z]` 与 55 位 SHA-256 base26 承担内部主键、客户端可见投影标签、以及模型可见 URI 与脱敏占位符，带来四类问题：

1. 客户端思考框与导出 Markdown 中直接暴露晦涩机器定界符 `<!--sp:<28位>:p:0:s-->` … `<!--sp:<28位>:p:0:e-->`，且成对重复整串 28 位 ID 与默认序号；
2. 具备隐藏元数据槽位的 Open Responses、Anthropic Messages 与 Google Gemini 仍向可读思考文本注入定界符或裸标记；
3. 模型频繁读写的 `stravia://artifacts/<55位>`（34–35 tokens）、`stravia://turns/<28位>`（21 tokens）、`stravia://history/<root>/<interaction>` 与 `<!--sr:<28位>-->`（20 tokens）浪费大量 token 且容易抄写出错；
4. 平台内部实体主键混用纯随机 `[a-z]{28}` 与零散 `UUIDv4`，缺少时间顺序性与实体类型前缀。

## 决策

1. **三层正交标识体系（`stravia-runtime-contract::identifier`）**：
   - **内部实体 ID（TypeID）**：采用 `{prefix}_{26-char lowercase Crockford Base32 UUIDv7}`，零外部 TypeID 依赖实现，使用单调 RFC 9562 UUIDv7 提升 SQLite / PostgreSQL B-Tree 写入局部性。通过编译期 `TypeIdPrefix` 枚举与强类型实体包装 `TypeId<P>`（如 `ApiKeyId`、`ProviderId`、`RouteRecordId`、`TargetRecordId`、`GenerationChainId`、`UploadId` 等）统一注册 24 个稳定小写前缀（`key`、`prv`、`wprv`、`adm`、`oau`、`pxy`、`rul`、`rte`、`tgt`、`int`、`run`、`trn`、`att`、`req`、`cmp`、`trc`、`crsh`、`op`、`job`、`tsk`、`upl`、`gch`、`plg`、`wrk`），收口核心内部实体 `new_id()`、Route/Target 与 `generation_chain` 内部 admission/lease/checkpoint/boundary ID（保留外部协议与上游厂商要求 UUID 格式的 `user_prompt_id`/`logical_turn_id`/`context_window_id` 及安全 Bearer Token）。
   - **LLM 可见紧凑词表 ID（`v1` 冻结 2048 词）**：离线筛选 2048 个安全 ASCII 英文词（3–7 字母、无缩写/禁用/注入词，经 `o200k_base`、`cl100k_base`、Llama 3、Qwen 2.5、Gemma 2 与 DeepSeek-V3 实测验证：5/6 分词器 2048/2048 单 token、DeepSeek-V3 >98% 空格单 token、`o200k_base ∪ cl100k_base` 全 419 万对 CamelCase 零合并、零 Betterleaks 误报）并静态冻结为 `vocab_v1.rs`（`DO NOT EDIT OR REORDER`）。固定 7 词 = 77 bit 熵，支持两种无损可逆形态：
     - URI / 标记 / 签名用无分隔 `CamelCase`（如 `AppleDataNodePathUserCodeLink`），覆盖 `stravia://turns/`、`stravia://artifacts/`、`stravia://tool-executions/`、`stravia://history/` 与 History Marker；
     - 可逆脱敏占位符用空格分隔小写词 `<!-- Stravia Secret · <7 words> -->`，流式还原升级为 `marker::check_prefix` 有界状态机，支持跨任意字节切片与 JSON `\u00b7` 转义。
   - **Artifact 内容寻址与外显 ID 解耦**：在 `artifacts` 表新增 256-bit hex `content_digest` 列及部分唯一索引（migration `0078_artifact_content_digest.sql`，SQLite 与 PostgreSQL 同步），新建 Artifact 先按完整 `content_digest` 复用，未命中则经域分离 SHA-256（`stravia-artifact-id-v1\0`）确定性派生 77-bit 紧凑词表 ID（碰撞时递增 attempt 并在候选循环内加发布锁）。

2. **第一层——三协议隐藏载体消灭可读思考标签**：
   - **Open Responses**：受保护思考块预览文本不再包裹投影定界符，Marker 令牌升级为 `<!-- Stravia Ref · <id> -->` 写入 `reasoning.encrypted_content`；
   - **Anthropic Messages / Google Gemini**：跨厂商受保护思考块不再向 `thinking` / `thought` 文本注入定界符或裸标记，改为在 `thinking.signature` / `thoughtSignature` 写入 `stravia:h:<id>`（与平台工具活动共用同一可控签名机制，并保留空思考块上的 Stravia 签名不丢弃、流式发出 Stravia 签名后立即收口思考块防止相邻块粘连）。

3. **第二层——OpenAI-compatible Chat 按载体分治的友好标签**：
   - 纯文本思考框（`reasoning_content`）：成对徽章 `[Stravia · Thinking · <id>]` … `[/Stravia]`（`ordinal > 0` 时附 ` #<ordinal>`），无预览时发裸锚点 `[Stravia · Ref · <id>]`；与 `[Stravia · <Tool>]` 平台工具活动保持视觉一致且互不误剥离；
   - Markdown 正文（Post-Text Thinking 与正文锚点）：`<!-- Stravia Thinking · <id> -->` … `<!-- /Stravia -->` 与 `<!-- Stravia Ref · <id> -->`；
   - 闭合标签不再重复 ID 与默认序号；成对预览标签本身即承担恢复锚点，不再重复输出独立裸 Ref 标记；流式编码器按 UTF-8 边界缓冲并对模型正文中的新旧私有前缀做安全转义；`activity_title` 清洗同步拦截新前缀。

4. **短期单向写、双向读兼容**：
   - 所有新写入严格只生成新格式；
   - 共享契约层集中提供 `is_accepted_llm_id`、`is_accepted_artifact_id`、`is_accepted_upload_id` 等双读判定；语法解析器、签名编解码、`StraviaRead` 路径与脱敏流式还原均同时识别新格式与旧 28/55 位格式及旧标记（`<!--sh:...-->`、`<!--sp:...-->`、`<!--sr:...-->`、`stravia_sh:...`）。

## 后果

- Open Responses / Anthropic / Gemini 跨厂商受保护思考预览实现零可见标签；OpenAI Chat 思考标签与工具活动视觉统一且单对 token 消耗降低约 58%；Artifact / Turn / Redaction 占位符 token 消耗降低 35%–63%；
- `vocab_v1.rs` 一经冻结永久不可改动词条或顺序；后续若需新增词表必须引入独立版本号；
- 当生产实例平稳度过最大 `log_retention_days` 窗口后，可按集中标记的 legacy 读路径一次性退场清理。
