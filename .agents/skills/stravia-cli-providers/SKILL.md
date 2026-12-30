---
name: stravia-cli-providers
description: Stravia 供应商、模型、复制回执与配额重置。
---

`stravia provider list --fields data.items.id,data.items.name` → `stravia provider model-list "$ID"`。

`stravia provider copy "$ID" --input "$FILE" --idempotency-key "$UUID" --dry-run`。正文按 `describe provider copy --schema request`，配额重置改查 `provider allowance-reset`。每笔新操作独立 UUID v4，须与正文 request_id 一致。脱敏预览不提交，获准后原参数改用 `--yes`。

exit 5–7 先查源端 `stravia provider copy-status "$ID" "$UUID"` 或 `stravia provider allowance-get "$ID"`，勿换号重发。
