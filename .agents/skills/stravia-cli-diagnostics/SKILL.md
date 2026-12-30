---
name: stravia-cli-diagnostics
description: 用 Stravia CLI 翻页排查平台错误、检查性能快照、导出诊断 ZIP 或兑换一次性下载票据。
---

1. `stravia logs platform-errors --limit 20 --fields data.items.id,data.next_cursor`。下一页保持原筛选，追加 `--cursor "$CURSOR"`，原样传递 `data.next_cursor`，为空即停。`stravia logs platform-error "$ID"` 查详情。普通交互日志的显式 Unix ms 窗口最长 24 小时；平台错误可单独给上下界，不套用统计对齐规则。
2. `stravia performance recording` → `stravia performance snapshot` → `stravia performance export`。先看摘要；需要完整文件时用 `stravia performance export --output "$NEW_ZIP"`，不要自行开启录制。
3. `stravia logs platform-error-bundle "$ID" --dry-run` 预览。获准后改用 `--yes --output "$NEW_ZIP"` 签发并兑换票据；只保存票据用 `--to-file "$NEW_JSON"`，二者互斥。仅写入受控目录的新文件，不展示票据或原始包。

exit 4 核对身份与权限；非零退出先检查 `commit_state`、目标文件及票据是否已用，勿盲目重签。
