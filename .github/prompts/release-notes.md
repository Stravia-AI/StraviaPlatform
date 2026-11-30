# Stravia 用户向双语更新日志写作规范

本文件是 Stravia Release Notes 的唯一写作口径，供本地 `releasing` skill 与 `.github/workflows/release.yml`（`pi` 只读生成任务）共同遵循。

## 目标读者与表达原则

读者是安装和使用 Stravia Desktop / Server 的个人开发者与普通用户，不是当前仓库的代码维护者。

1. **按「使用场景 / 功能变化 + 实际用处」书写**：每条说清用户能做什么、体验变好了什么或避免了什么故障，避免罗列底层实现步骤。
2. **中英双语自然地道且信息对等**：
   - 中文使用清晰自然的中文产品表达，不带翻译腔；英文使用简洁直接的英文产品表达。
   - 两个语言的非空分类一致，重要功能、修复与升级提示一一对应，不出现一侧遗漏。
   - 页面和控件名称以仓库 `frontend/stravia-webui/messages/zh-CN.json` 与 `en-US.json` 的真实界面文案为准。
3. **只写用户可感知的变更，主动过滤工程噪音**：
   - **必须收录**：新增产品功能、界面与交互改进、性能/内存/稳定性提升（说明可感知结果）、用户可见 Bug 修复、供应商/模型兼容性修复、破坏性变更或需用户手动配合的升级事项（例如更新独立供应商插件、调整代理或配置）。
   - **必须省略**：纯内部重构、CI/CD 流水线与缓存优化（`sccache`、`cargo-nextest` 等）、单元测试/E2E 补齐、代码格式化、文档微调、重复的六平台人工 smoke 免责模板。
4. **禁止泄露内部实现标识**：
   - 不出现 SQL migration 文件名/编号（如 `0061_target_config_mode.sql`）、Rust crate 名（`stravia-core`、`stravia-vendor-*`、`stravia-protocol-codec`）、内部结构体/数据库字段名、TLS JA4 指纹、protobuf 字段号、`aws-lc-rs` 等底层库名。
   - 供应商插件对齐（如 Antigravity / Devin / OpenAI Codex / OpenCode Free）合并概括为「同步适配新版官方协议，提升连接兼容与响应稳定性」，仅在确实重新构建了对应独立插件时提醒用户在「供应商插件」页面更新。
5. **Beta 预发布版本**：
   - 在 `highlights` 中明确标明这是测试版（Beta），聚焦本版可体验的新改动与待验证重点；若属于正式版，完整覆盖自上一个正式版以来的所有累积面向用户变更。

## 正反改写示例

- **路由目标配置**
  - 反例：`Added Route target shared configurations (config_mode: shared | custom, via migration 0061_target_config_mode.sql) and POST /api/v1/models/{route_id}/target-groups/thinking-map/reset.`
  - 正例（中）：`**路由支持共享配置与分组管理**：同一模型的多个账号现在可按优先级分组并共享参数配置，支持批量添加与拖拽排序，管理多账号渠道更省心。`
  - 正例（英）：`**Shared Route Configuration & Grouping**: Multiple accounts for the same model can now be grouped by priority with shared settings, batch add, and drag-and-drop ordering.`

- **供应商插件协议对齐**
  - 反例：`Aligned antigravity with CLI 1.5.19: buffered Content-Length, CORTEX_TRAJECTORY_SOURCE_CLI, 5-part requestId, refreshed capture fixtures.`
  - 正例（中）：`**同步适配主流供应商新版协议**：更新 Antigravity、Devin、OpenAI Codex 与 OpenCode Free 协议兼容，降低对话中断与校验报错风险。`
  - 正例（英）：`**Updated Vendor Protocol Compatibility**: Aligned Antigravity, Devin, OpenAI Codex, and OpenCode Free with recent upstream changes for more reliable connections.`

## 核实边界（使用只读工具时）

- 仅当某个 commit 描述模糊、需要确认真实功能用途或界面名称时，使用只读工具查看改动文件或 `frontend/stravia-webui/messages/`，不要遍历无关目录。
- 所有陈述必须以提供的变更上下文和实际源码为依据；不臆测未实现的功能，也不虚报未包含在本次发布中的插件更新。

## CI 结构化输出要求

当以自动化模式生成更新日志时，最终回复**只输出一个合法 JSON 对象**（不含额外解释、寒暄或多余文本），结构如下：

```json
{
  "zh_cn": {
    "highlights": "1 到 2 句话总结本次更新最值得升级的核心价值。",
    "added": [
      "**功能标题**：一句话说明新增能力与实际用处。"
    ],
    "improved": [
      "**优化标题**：一句话说明体验或稳定性提升。"
    ],
    "fixed": [
      "**修复标题**：一句话说明解决了什么用户可见问题。"
    ],
    "upgrade_notes": [
      "如无需要用户注意的升级事项，此数组留空 []。"
    ]
  },
  "en": {
    "highlights": "One or two sentences summarizing the key value of this release.",
    "added": [
      "**Feature Title**: Concise description of what users can now do and why it helps."
    ],
    "improved": [
      "**Improvement Title**: Concise description of the UX, performance, or reliability gain."
    ],
    "fixed": [
      "**Fix Title**: Concise description of the user-visible issue resolved."
    ],
    "upgrade_notes": []
  }
}
```

要求：
- `zh_cn` 与 `en` 均必填；`highlights` 必须为非空字符串；每个语言在 `added`/`improved`/`fixed`/`upgrade_notes` 中至少有一条实质条目。
- 空分类使用空数组 `[]`，不要写“无”或“None”。
- 数组元素内不要自带行首 `- ` 或 `* ` 列表符号，由渲染脚本统一添加。
