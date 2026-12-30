---
name: stravia-cli-workspace
description: Stravia 登录、项目绑定、worktree 继承与访问拒绝。
---

- exit 3：`stravia auth login --instance "$ORIGIN" --profile "$PROFILE"`，无头加 `--device`。固定 `STRAVIA_PROFILE`；环境 `STRAVIA_API_KEY` 优先且仅适用所属项目工具，管理用 OAuth。
- `stravia status --fields instance,project,project_source` → `stravia project list --fields data.items.id,data.items.name` → `stravia init --project "$ID" --no-key`。`project bind` 同样只选已有项目。Git worktree 默认共享，`--local` 限当前树。
- `--no-key` 沿用登录；`--create-key` 签发常规项目 Key，非交互还需 `--yes`。exit 4 核对可见项目；不可见不证明不存在，创建须明确授权。
