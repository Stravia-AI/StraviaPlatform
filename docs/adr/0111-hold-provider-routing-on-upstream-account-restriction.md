---
status: accepted
---

# 上游账号受限或需验证时持久化挂起 Provider 路由资格

## 背景与决策

当上游明确返回账号级拦截证据——要求人机/身份验证（`verification_required`）、提交申诉（`appeal_required`）或已停用/封禁账号（`account_suspended`）——且单纯刷新 OAuth Token 或短暂等待无法恢复时，Core 持久化挂起该 Provider 的路由资格（`provider_account_holds`）。

挂起由**双入口**触发并共用同一份持久化状态：

1. **推理与管理调用路径**：Vendor 插件在识别出确定性账号级拦截证据后，通过既有 `vendor.wit` 的 `model-error-kind::other(string)` 上报结构化信号（零 WIT ABI 破坏），不走 `ErrorKind::Auth`（避免误标凭据失效或陷入无意义的 OAuth 刷新循环，例如 Codex `401 account_deactivated` 在 OAuth 刷新仍 200 时被停用）。Core 落库挂起并使当前未提交输出的请求立即 `TryNextTarget` 切换至同路由其他健康目标。
2. **额度检测路径**：额度刷新返回验证/申诉载荷时同步落库挂起，保留上游提取的可信操作链接（`action_url` / `learn_more_url`，宿主校验绝对 `http(s)`、无 userinfo、长度 ≤ 4096）。

挂起与管理员启用开关（`is_enabled`）、Target 瞬态冷却、凭据失效（[ADR-0073](0073-mark-provider-credential-invalid-on-upstream-auth-rejection.md)）及额度守护暂停（[ADR-0078](0078-suspend-provider-routing-on-guarded-allowance-exhaustion.md)）彼此独立：

- 路由装配跳过所有已挂起 Provider 的 Target；若某路由全部合格 Target 均因账号挂起被排除，返回明确的 `account_held` 错误而非模糊的 `model_unavailable`。
- 后台定时额度采样与守护暂停的 `reset_at` 自动唤醒均跳过已挂起 Provider，彻底消除无意义的周期性上游撞击与日志噪声；OAuth 自动刷新不自动解除挂起。
- 挂起写入采用代际条件写（校验 `providers.revision`、OAuth `connection_id` 与 `evidence_at_micros > cleared_at_micros`），防止已清除或更换凭据后的旧在途请求回写复活挂起。
- **取链不等于复位**：`POST /providers/{id}/account-hold/links` 优先返回本次探针中与当前限制匹配的安全 `action_url` 和 `learn_more_url`。申诉地址可能只出现在推理请求的 403 响应中，额度可读时不一定返回。仅当探针前后仍是同一次申诉挂起时，才用通过校验的持久化链接逐项补缺。无可用链接返回空对象。取链不调用恢复接口、不清除挂起、不发布额度快照。
- **一次性验证链接不复用**：打开、查看、复制或了解原因时，管理界面可直接使用当前申诉挂起中对应的安全链接；缺少该链接时再取链。验证操作始终重新取链，不使用挂起记录或额度快照中的旧地址。刷新状态的 `/resume` 仍只返回本次探针提供的链接。
- **永不自动恢复，但必须允许管理员手动复位**：管理员点击「刷新」才发起恢复探针，优先读取额度，不支持额度时检查已保存连接。普通验证挂起可由明确刷新额度成功或已保存连接凭据验证通过解除。**申诉挂起不能靠额度可读、凭据有效或其他验证要求解除**，也不自动发起推理。没有明确解除证据时继续暂停，管理员确认恢复后可「手动复位」（`force: true`，不探测上游直接清除并推进 `cleared_at_micros`），或更换凭据、重新授权 OAuth。仅修改配置、重新保存相同凭据或刷新 OAuth Token 不解除申诉挂起。

## 权衡

- **不复用 Target 冷却**：进程内冷却会在超时后半开探活，反复撞击已封禁或待验证账号；跨重启丢失状态。
- **不复用 `is_enabled`**：自动关停会覆盖管理员意图，难以区分「人工停用」与「上游拦截」。
- **不复用 `credential_status = 'invalid'`**：凭据失效要求重新授权并会遮盖额度页的验证/申诉链接；且部分封禁态（Google `VALIDATION_REQUIRED`、Codex `account_deactivated`）OAuth 刷新仍成功。
- **不复用 `provider_allowance_suspensions`**：守护暂停绑定了额度护栏与 `reset_at` 自动唤醒，语义不兼容。
- **按 Vendor / 官方直连作用域收敛关键词，禁止裸 403 封号**：不同厂商对 403/401 语义差异极大（如 Kiro 用 403 表示 Bearer Token 无效、Command Code 用 403 `MODEL_NOT_IN_PLAN` 表示套餐未包含、OpenCode Free 用 403 `FreeTierError` 表示客户端门控、中转站会透传上游账号文案）。因此只在专属插件与 Base 官方直连通道做确定性规则匹配，中转站与未知 403 绝不盲目封号。
