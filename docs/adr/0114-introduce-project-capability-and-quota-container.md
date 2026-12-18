---
status: accepted
---

# Introduce Project as capability, route, and aggregate quota container

> **额度和主体扩展，尚未上线**：切换前，项目与 API Key 两层共同限制消费和 RPM。按 [ADR-0117](0117-user-project-and-key-quotas.md) 切换后，CLI 和个人密钥还共享跨项目的用户消费与 RPM 上限；项目共享密钥不占个人额度。用户层不新增路由或工具白名单。CLI 文件、续读和任务按用户与项目共同隔离，不合并各 Key 的私有数据。下文的入站 MCP 入口另由 [ADR-0116](0116-replace-inbound-mcp-with-cli.md) 取代。

## 背景与问题

早期架构将高级能力开关配置在实例级全局门禁上（[ADR-0016](0016-gate-advanced-capabilities-and-separate-transparent-injection.md)），同时将模型路由白名单、MCP 访问开关与透明注入细项集合分散绑定在每把独立 API Key 上（[ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md)）。当同一实例服务多个业务场景或客户端环境时，这种结构导致：

1. **多场景配置无法复用与差异化**：无法为不同工作负载单独开启或覆写联网搜索、多模态理解、媒体生成、可逆脱敏与历史回看配置；全局关闭某项能力时也无法仅为特定工作负载显式开启。
2. **API Key 职责过重与配置漂移**：新增或轮换 API Key 时必须重复维护路由白名单与能力集合。
3. **缺少聚合护栏**：无法对一组关联 API Key 施加统一的总 RPM 上限、总消费上限与统一启停/有效期控制。

## 决策

在核心层引入 **项目（Project）** 作为一组 API Key 共享的配置、模型路由权限与聚合配额容器，同时保持 **主体（Principal）** 作为数据隔离边界：

1. **N:1 归属与受保护默认项目**：
   - 每把 API Key 严格归属一个 Project（`api_keys.project_id NOT NULL REFERENCES projects(id) ON DELETE RESTRICT`）。
   - 实例迁移自动创建且通过部分唯一索引保证至多存在一个受保护的 **默认项目（Default Project，`is_default = true`）**。默认项目不可删除，但允许改名、修改描述与编辑配置。
   - 创建 API Key 时省略 `project_id` 自动归入默认项目；更新 API Key 支持改绑至其他已存在项目。
   - 删除非默认项目时，若其下仍有 API Key 或注册的 `ProjectLifecycleHook` 返回阻塞项，均以 `409 Conflict` 拒绝；仅在无归属 Key 且无扩展阻塞时允许删除并回调 `on_project_deleted`。

2. **Principal 数据隔离边界不变**：
   - 单个 API Key 对应的 `Principal` 继续作为生成链（Generation Chain）、轮次链（Turn Chain）、文件资产（Artifact）、历史回看（History Recall）与可逆脱敏映射（Redaction Mapping）的严格隔离边界。
   - 同项目内的多把 API Key 共享项目配置、模型路由范围与项目总配额，但彼此的对话历史、资产与脱敏映射永不互通。
   - API Key 改绑项目后，历史统计与已累加的项目消费保留在原项目，新请求起按新项目鉴权与计费。

3. **全局默认模板 + 项目覆写（演进 ADR-0016 与 ADR-0097）**：
   - 全局高级功能配置演进为「全局默认模板」，项目按能力粒度选择「继承全局」或「项目覆写」（含独立启停与参数覆写）。
   - 内置能力开关在项目内统一控制显式调用、透明注入候选与内置 `/mcp` 暴露；API Key 侧逐步收敛为单布尔开关 `transparent_injection_enabled`，替代 [ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md) 中的每 Key 透明注入细项集合，并演进 [ADR-0016](0016-gate-advanced-capabilities-and-separate-transparent-injection.md) 中的平台级硬门禁模型。
   - 本变更采用 Expand → Migrate → Contract 阶段推进：核心骨架先行引入 `projects`、`project_models`、`project_spend` 与 `api_keys.project_id`，待后续纵切完成策略迁入与存量聚类迁移后再移除废弃列与旧关联表。

4. **中性扩展缝**：
   - 在 `ApiKeyAccessRecord`、`AuthenticatedPrincipal`、`PolicyRequestContext`、`McpContext` 与 `PublicReadFetchPolicyRequest` 中透传 `project_id`。
   - 在 `GatewayExtensions` 中暴露 `ProjectLifecycleHook`（`before_delete_project` / `on_project_deleted`）。
   - 在 WebUI 扩展注册表中暴露能力门控的 `projectDetailTabs`（`'project-detail:tabs'`）与 `'project-web-search:fetch-extensions'` 插槽，供可选扩展模块按项目挂载详情选项卡与子面板。

## 权衡与后果

- **优点**：消除多 Key 重复配置，支持按项目差异化覆写高级能力与施加总配额护栏，同时保持 Principal 级数据安全不变量与轻量级 API Key 模型。
- **代价**：运行期鉴权与准入需要同时检查 Project 与 API Key 两层状态；存量升级需要按有效策略指纹聚类迁移以保证不放宽已有 Key 的权限边界。
