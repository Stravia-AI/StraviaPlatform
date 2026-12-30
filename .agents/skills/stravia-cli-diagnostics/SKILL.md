---
name: stravia-cli-diagnostics
description: Stravia 平台错误翻页、性能与诊断包下载。
---

- `stravia logs platform-errors --limit 20 --fields data.items.id,data.items.domain,data.next_cursor`。保持筛选，用 `--cursor` 原样续页至空；详情也按需投影。
- `stravia performance snapshot` → `stravia performance timeline` → `stravia performance export`。默认摘要，完整包加 `--output` 指向私有新文件。
- `stravia logs platform-error-bundle "$ID" --body '{}' --dry-run`。获准后把预览标志换为 `--yes --output "$ZIP"`；仅保存票据改用 `--yes --to-file "$JSON"`。失败先查交付状态，不重放票据。
