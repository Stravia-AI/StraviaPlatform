---
name: stravia-cli-tools
description: 调用 Stravia 项目工具，区分 StraviaRunCode、MCP 与 Browser 的工具和管理路径，获取非流式页面快照。
---

1. 项目工具独立发现：`stravia tools list --project "$ID"` → `stravia tools describe "$NAME" --project "$ID"` → `stravia tools call "$NAME" --project "$ID" --args - < "$FILE"`。按当前凭据返回的 schema 构造输入；需要宿主范围时三步使用同一 `--scope`。先核准调用副作用，工具调用不是管理 `--dry-run`。
2. `StraviaRunCode` 仅在工具目录实际列出且具备所需项目 Key 时调用。OAuth 的 `stravia js sessions list` 是管理查询，不表示能执行脚本或读取源码。外部 MCP 用 OAuth 查 `stravia mcp overview`，可调用的工具仍以项目目录为准。
3. 有授权且会话活动时，`stravia browser sessions snapshot "$SESSION"` 读单次文本，`stravia browser sessions screenshot "$SESSION" --output "$NEW_PNG"` 保存单帧。只取快照，不开实时流；Membership 只读 `stravia membership status`。

先看 `describe` 的 `timeout_hint_secs`，不要缩短默认等待。exit 1 超时先查任务或会话；409 检查活动状态；exit 4 用 `stravia status` 核对授权、项目、许可和本地工具偏好。
