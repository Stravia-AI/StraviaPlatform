---
name: stravia-cli-stats
description: Stravia 用量、费用、统计窗口与遥测。
---

默认当前项目；全实例显式加 `--global`（返回 project_id=null），与 `--project` 互斥。

`stravia stats overview --start-at "$START" --end-at "$END" --fields project_id,data.total_requests,data.total_input_tokens,data.total_output_tokens,data.billing`

两端同省或成对，Unix ms，左闭右开，`0 < START < END`，均对齐 15 分钟（900000 ms）。400 查 `params.suggested`，勿擅改范围。空窗请求数为零时输入输出可为 null；非空不依赖合计字段。

`stats series --bucket` 用秒（900 的正倍数）。`worker telemetry ID --window` 选 1h、6h、24h 或 7d。
