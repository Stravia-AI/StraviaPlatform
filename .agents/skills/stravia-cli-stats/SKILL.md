---
name: stravia-cli-stats
description: 用 Stravia CLI 查询用量、费用和时间序列，修正时间窗口，区分空窗口与缺失数据。
---

1. `stravia describe stats overview` 核对参数。默认当前项目；跨项目需明确授权并改用 `--global`，与 `--project` 互斥。
2. 最近一个已结束的统计桶（Unix 毫秒）：

```sh
end=$(( $(date +%s) / 900 * 900000 ))
stravia stats overview --start-at "$((end-900000))" --end-at "$end" --fields project_id,data.total_requests,data.total_tokens,data.billing
```

起止都省略或成对给出，左闭右开，`0 < start_at < end_at`，两端对齐 15 分钟（900000 ms 的倍数），无固定跨度上限。`stats series --bucket` 则用秒，取 900 的正倍数。`stats runtime-resources --range hour` 用预设范围。

exit 2 查命令帮助；HTTP 400 查看 `params.suggested`，若修正会改变用户指定区间，先说明差异。exit 4 用 `stravia status` 核对范围。空窗口只报告已返回的零值，缺失或 null 不推断为零；不同分组的消费不要叠加。
