# Web Search 与 Web Fetch

Web Search 返回搜索报告，包含答案、可用来源及限制说明；Web Fetch 读取具体公网 URL，不启动研究会话。
两者经同一个 [StraviaRead](agent-core.md#straviaread-统一读取契约) 入口，共用 Web Search 平台 Gate 和 `web_search` 注入项；
显式调用与 CLI 的权限见[平台能力门禁与透明注入](agent-core.md#平台能力门禁与透明注入)。

[stravia-web-search](../../backend/crates/stravia-web-search/) 拥有搜索执行、External Route backend 与配置策略。
Core 通过宿主接口提供外部搜索执行与权限校验，并装配公开工具和管理入口。
基础来源及网络执行归 [Web Access Provider](web-access-providers.md)，不用完整搜索接口替代基础抓取。

## 接入客户端直连 API

`POST /v1/web/search` 同步执行一次完整搜索。用 `Authorization: Bearer <Stravia API Key>` 鉴权，发送 `Content-Type: application/json`。不需要透明注入或对话模型。使用该 Key 所属项目当前生效的联网搜索开关和后端绑定，不允许客户端自选路由。示例：

```json
{
  "query": "这个项目支持哪些操作系统？",
  "allowed_domains": ["example.org"]
}
```

解压后的 JSON 请求体最多 1 MiB。`query` 必填，须为非空白字符串，原文按 UTF-8 计最多 64 KiB。可选 `allowed_domains` 是字符串数组，规范化和去重前最多 20 项，每项须为非空域名；空数组与省略等价。它仅约束搜索来源，不授予额外网络访问权限。不接受其他字段，包括 `question`、`model`、`blocked_domains`、`recency` 和 `max_results`。

成功时 HTTP 200 一次返回完整报告，例如：

```json
{
  "answer": "支持 Linux 和 macOS [1]。",
  "sources": [{"id": 1, "url": "https://example.org/platforms", "title": "支持的平台"}],
  "limitations": ["未找到 Windows 支持情况的说明。"]
}
```

- `sources` 按后端报告顺序列出，整数 `id` 从 1 开始，`title` 可省略。答案中能对应到本次报告来源的引用转为 `[1]` 等编号，普通数字不变。编号不代表相关度排名，平台不核实来源或补造引用。
- `limitations` 是搜索后端指出的证据或覆盖范围局限，不是额度或执行错误。没有来源或局限说明时，相应字段为 `[]`，不表示证据完整。
- 输入无效返回 400，认证失败返回 401，权限不足或项目未启用搜索返回 403，Key 或项目限额触发返回 429。上游失败、路由不可用、超时等返回非成功状态及网关 `error` 对象，不返回部分报告。
- 请求按所选 Key 和项目准入、观测与计费，并提交搜索轮次；直连响应不包含内部资源路径、分页、流式事件或后台任务引用。长搜索可能超过反向代理等待时间，断开不能保证上游停止计费，也不能凭任务引用取回结果。请勿自动重发；同一路由内仍按已有策略重试或切换目标。

## 搜索输入与报告

`path: "stravia://search"` 开始新搜索；`body.question` 是非空白搜索文本，最多 64 KiB。
可用 `body.allowed_domains` 透传域名约束给搜索插件：原始列表最多 20 个非空条目，域名规范化并去重；
空列表与省略等价。该列表不授予网络访问权限，也不支持 `blocked_domains`。

成功结果包含 Turn `path`、`completion`（恒为 `complete`）及 `report`。示例中的 ID 是占位符：

```json
{
  "path": "stravia://turns/<id>",
  "completion": "complete",
  "report": {
    "answer": "已核对的结论 [stravia://turns/<id>/sources/1]",
    "sources": [
      {"path": "stravia://turns/<id>/sources/1", "url": "https://example.com/source", "title": "来源标题"}
    ],
    "limitations": []
  }
}
```

- External 采用供应商返回的答案、来源 URL、标题与限制说明，将来源按序投影为当前 Turn Path 加 `/sources/<ordinal>`，
  并把正文中的 `[sc:<id>]` 替换为对应 Turn 来源路径；不对报告内容、来源地址、DNS 或引用完整性做后置校验。
- `complete` 表示请求已完成，不保证答案有网页佐证。Antigravity 返回完整文本但没有可用于答案的网页引用时，`report.answer` 保留原文，`report.sources` 为空，`report.limitations` 提示答案未经网页来源核实。此时不会因缺少引用而重试。

完整报告直接提交；长答案交付复用 [Read Snapshot](agent-core.md#straviaread-统一读取契约)。
来源列表不会为了答案分页而被裁剪。

## 协议原生搜索适配

客户端声明协议原生搜索（Open Responses `web_search` 或预览变体、Anthropic Messages 版本化搜索、Gemini `googleSearch` 或 Chat `web_search_options`）时，`WebSearchHook` 校验访问权限与 `allowed_domains`（拒绝 `blocked_domains` 与超限列表），从发往上游的请求中剥离原生搜索声明，将查询合并到 `StraviaRead`，不要求开启透明注入。即使另有显式读取声明，原生域名限制仍适用。网页读取独立按显式来源和[本轮透明注入范围](agent-core.md#避免与客户端插件重复提供工具)决定。

对于 Anthropic Messages 入口，每次经 `StraviaRead` 完成的搜索还会向客户端投影原生 `server_tool_use`（ID 带 `srvtoolu_stravia_` 前缀）与 `web_search_tool_result` 块，并在 `usage.server_tool_use.web_search_requests` 中计次（覆盖流式 SSE、非流式响应及跨协议上游）。多轮回放时，入站接受这些块，出站到任意上游前统一剥离 `srvtoolu_stravia_` 合成块，真实搜索上下文通过 Platform History Marker 恢复。

## Search Turn 与续接

Search Turn 是 Principal 内不可变的搜索结果，存储类型是 `web_search`。
成功报告的 `stravia://turns/<id>` 为显式引用；没有隐式 latest。

External Search 结果保留报告与来源引用，但没有跨请求研究会话。
对已有 Search Turn 发起续接会明确失败（`continuation_unsupported`）；
对不存在或他人的 Turn 发起续接返回 `turn_unavailable`。
模型可直接把报告中的来源引用 `stravia://turns/<id>/sources/<ordinal>`（可附资源 `:` 选择器）传给 `StraviaRead`，由平台按当前 Principal 从该 Search Turn 解引用出对应来源 URL 并经 Web Fetch / 公网资源管线读取；不存在、过期、越权或序号越界统一报不可用。
保留规则见 [Turn Chain](agent-core.md#turn-chain-与-turn-reference)。

## External Route 后端

Web Search 仅支持 External Route 后端，绑定用途为 `web_search` 的 Route；`backend.route_id` 记录 Route 公开名称 `models.model_id`。
合格 Target 必须选择具备完整搜索能力的 [Vendor Plugin](vendor-plugins.md) 渠道与真实、非空的上游模型。
该用途不凭文本或图片输出模态判断，也不进入普通推理目录。

- 插件复用所选 Provider 的认证和连接，返回归一答案、引用与实际已知用量。
  基础链接列表不是完整报告；缺失用量不能伪造为零。
- 调用受请求取消、deadline 与响应大小约束。结果提交前可按 Route 策略对明确可重试的上游错误重试或切换 Target；
  取消、参数及权限错误不触发重试，提交后不重放。重试可能重复消费额度。
- 外部搜索直接保留插件返回的来源 URL，不做额外跳转追查。[Antigravity 插件](vendor-plugins.md#antigravity--antigravity)默认在返回报告前解析 Google Grounding 中转链接。
- 外部搜索不续接上游会话，即使上游支持续接标识；Web Fetch 独立选择自己的来源，不借用完整搜索 Route 抓页面。

## Web Fetch

Web Fetch 读取公开 HTTP(S) 资源（含由 `stravia://turns/<id>/sources/<ordinal>` 解引用出的来源 URL）。HTML 探测沿公网安全规则解开重定向后，将最终验证过的 URL 交给 Web Fetch 提取正文并转为 Markdown；JSON、XML 与纯文本读文本。
HTML 附问题不会替用户回答，返回 `question_applied=false`；
图片或 Office 问答由[多模态理解](media-understanding.md)处理。

`:raw` 获取一次正文并严格解码，依次采用 BOM、Content-Type charset、HTML meta、默认 UTF-8；
未知或损坏编码失败。默认阅读转换可有损，raw 正文不插入行号或提示。
未知二进制明确返回未读取信息，不能用下载冒充读取；下载不启动模型。

响应受来源、批量公平预算与超时限制。显式较大预算可以提高批量总量，但不能超过供应商限制。

例如 Exa 的 [Get Contents](https://exa.ai/docs/reference/get-contents) 结果保留 10,000 字符上限。
触顶时如实报告源截断，不把源截断伪造成还有续页。

## 安全与管理

- [Web Access 公网规则](web-access-providers.md#公网读取安全)适用于实际读取和重定向；
  静态筛查不能代替执行时检查。
- 网页及供应商输出不可信。普通进度事件只暴露标识、阶段、序号；
  错误不返回原始报文、凭据、请求头或堆栈。
- Admin 使用 `GET/PUT /api/v1/web-search/config` 与 `GET /api/v1/web-search/external-routes`；
  `web_search_config` 拥有 Revision、启停与 External Route 绑定。保存时提交上次读取的 `revision`；收到 `409` 后先重新读取配置，再决定是否保存。
- 未绑定时配置页不自动选择、绑定或启用；Route 绑定显式保存，启停不会提交草稿。
- 已绑定 Search Route 即使停用也须先解绑才能改用途；解除绑定后自动停用 Web Search。
  External Search 不要求 Web Provider。
