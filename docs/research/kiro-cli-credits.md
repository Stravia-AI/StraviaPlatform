# Kiro CLI 3.4.0 额度与 `GetUsageLimits`

Kiro CLI 3.4.0 随附的 Kiro Agent Server SDK 定义了请求与响应结构。下表区分[两次 ACP 采样](kiro-cli-request-alignment.md)；它们都不是新版 CLI 的额度复测。

## 请求与实测范围

| 样本 | 请求 | 能确认的事实 |
| --- | --- | --- |
| 隔离 ACP，合成 API Key | `POST /`，`tokentype: API_KEY`，合成 Bearer，正文 `{"origin":"KIRO_CLI"}` | 观察到请求形态，未使用真实账号或调用公网模型。 |
| Linux ACP，已登录账号 | 美国区管理端点，正文含 `profileArn`，不发送 `TokenType: API_KEY` | HTTP 200。响应含 `nextDateReset`、`overageConfiguration`、`subscriptionInfo`、`usageBreakdownList` 和 `userInfo`。没有活动试用或赠送额度样本。 |

隔离样本的 `x-amz-target` 为 `KiroControlPlaneBearerService.GetUsageLimits`，`content-type` 为 `application/x-amz-json-1.0`；还包含 `amz-sdk-invocation-id`、`amz-sdk-request: attempt=1; max=1` 和 AWS SDK、客户端 UA。运行区域决定管理端点 `management.{us-east-1,eu-central-1}.kiro.dev`，与模型发现一致。插件不复刻安装指纹，向宿主发起一次请求，成功响应上限为 1 MiB，传输和上游错误向上传递。

## 字段解释与限制

- **单位**：实连样本中 `resourceType: CREDIT` 对应 `unit: INVOCATIONS`，按 credits 展示。未给单位的 `AGENTIC_REQUEST`、`CREDIT`，以及明确标注为 credits 的分项也按 credits 展示。未知维度使用通用单位，不把仅有百分比的 `limits` 换算为 credits。
- **用量与限额**：`usageBreakdownList` 中的精确值优先，余额按精确小数相减，缺失不补零。主额度、`freeTrialInfo`、每笔 `bonuses` 和超额用量分开，不求和。
- **有效期**：Smithy 定义的试用状态为 `ACTIVE`、`EXPIRED`；赠送另有 `EXHAUSTED`。只展示有效且未过期的条目。状态未知，或有截止时间却无法读取时钟时，不能确认权益。试用到期、赠送到期和重置时间从 epoch 秒转为毫秒。
- **超额与费用**：样本和 schema 均未确认 `overageCap` 的单位及其与 `currentOverages` 的关系。超额用量使用通用单位，不据此推算上限或剩余量，不把 `overageCharges` / `currency` 换算成 credits。`subscriptionInfo.subscriptionTitle`、`userInfo.email` 仅在上游提供时使用，不推断套餐、价格或计费类型。
- **额度守护**：以 `resourceType` 和 `dimensionType` 标识额度池，赠送项还使用 `bonusCode`，不用数组下标。缺少资源类型、活动赠送缺少代码或身份重复时，拒绝响应，避免把守护绑定到另一额度池。

## 证据边界

精度优先级、试用、赠送、超额、时间转换、部分字段、未知维度、纯百分比数据和异常响应由合成夹具覆盖。它们不证明真实余额或计费行为。本文不记录账号标识、邮箱、凭据或实际额度。

官方资料：[计费](https://kiro.dev/docs/billing/)、[附加额度](https://kiro.dev/docs/billing/add-on-credits/)区分试用和额外分配；[超额说明](https://kiro.dev/blog/cap-prepay-overage/)区分团队超额上限与个人预付额度。
