---
name: stravia-cli-workspace
description: 配置 Stravia CLI 的 OAuth、档案与项目绑定，核对 worktree 继承，排查未登录、项目不可见或 Key 不匹配。
---

1. 管理操作使用 OAuth：`stravia auth login --instance "$ORIGIN" --profile "$PROFILE"`，无头终端加 `--device`。由用户核对实例后批准。后续固定 `STRAVIA_PROFILE` 或逐次传 `--profile`。
2. `stravia status --json --fields instance,project,project_source` 核对身份范围，再用 `stravia project list --fields data.items.id,data.items.name` 取可见 ID。`stravia init --project "$ID" --no-key` 与 `stravia project bind --project "$ID" --no-key` 只选已有项目，不创建项目。
3. Git worktree 默认继承主工作区的共享绑定；`--local` 仅绑定当前工作树。在目标目录再运行 `stravia status` 验证。替换前先确认，勿自动加 `--yes`。

`STRAVIA_API_KEY` 优先于档案，只用于所属项目工具。管理命令应在未注入该变量的进程运行。exit 3 重新登录；exit 4 或 403/404 先核对实例、档案和项目，再按 `suggested_cmd` 列表或绑定。不可见不证明不存在；不要据此新建或重试写入。
