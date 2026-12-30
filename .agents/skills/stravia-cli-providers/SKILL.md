---
name: stravia-cli-providers
description: 用 Stravia CLI 查看供应商和模型，预览复制或配额重置，按请求 ID 核对复制回执。
---

1. `stravia provider list --fields data.items.id,data.items.name` → `stravia provider model-list "$ID"`。需要字段定义时查 `stravia describe provider copy --schema request`。
2. 每个新操作生成独立 UUID v4。`stravia provider copy "$ID" --input "$FILE" --idempotency-key "$UUID" --dry-run` 预览脱敏请求；文件由用户私下提供，正文 `request_id` 若存在必须一致。预览不代表提交成功。确认影响并获准后，保留同一参数及 UUID，将 `--dry-run` 换为 `--yes`。
3. `stravia provider copy-status "$ID" "$UUID"` 读回执，按返回的目标 ID 核验副本。配额重置另查 `stravia describe provider allowance-reset --schema request`，用独立 `--idempotency-key` 预览并确认，前后用 `stravia provider allowance-get "$ID"` 核对。

exit 4 核对 OAuth 权限；exit 5/6/7 分别表示结果未知、已提交后失败、部分提交。先查回执或状态，不要换 UUID 重发。不要分享凭据或完整输入文件。
