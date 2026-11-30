# Web Search 与 Web Fetch

Web Search 执行一次完整搜索并返回带来源的报告；Web Fetch 读取具体公网 URL，不启动研究会话。
两者经同一个 [StraviaRead](agent-core.md#straviaread-统一读取契约) 入口，共用 Web Search 平台 Gate 和 `web_search` 注入项；
显式调用与 MCP 的权限见[平台能力门禁与透明注入](agent-core.md#平台能力门禁与透明注入)。

[stravia-web-search](../../backend/crates/stravia-web-search/) 拥有搜索执行、External Route backend、配置策略和报告校验。
Core 通过宿主接口提供外部搜索执行与权限校验，并装配 MCP 和管理入口。
基础来源及网络执行归 [Web Access Provider](web-access-providers.md)，不用完整搜索接口替代基础抓取。

## 搜索输入与报告

`path: "stravia://search"` 开始新搜索；`body.question` 是非空白搜索文本，最多 64 KiB。
可用 `body.allowed_domains` 约束报告来源：原始列表最多 20 个非空条目，域名规范化并去重；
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

- `SearchReport` 对答案、来源数量和限制说明设上限。
- `Search Source` 使用当前 Turn Path 加 `/sources/<ordinal>`（十进制编号）；
  答案中的方括号引用与来源列表一一对应。
- 来源必须是规范化的公网 HTTP(S) URL，且通过 DNS 和已解析的允许域名约束。
  域名越界报 `source_outside_allowed_domains`，不删来源后发布貌似完整的报告。
- External 采用供应商来源与标题，并校验报告结构、引用完整性与公网地址。

完整报告先校验并提交；长答案交付复用 [Read Snapshot](agent-core.md#straviaread-统一读取契约)。
来源列表不会为了答案分页而被裁剪。

## Search Turn 与续接

Search Turn 是 Principal 内不可变的搜索结果，存储类型是 `web_search`。
成功报告的 `stravia://turns/<id>` 为显式引用；没有隐式 latest。

External Search 结果保留报告与来源引用，但没有跨请求研究会话。
对已有 Search Turn 发起续接会明确失败（`continuation_unsupported`）；
对不存在或他人的 Turn 发起续接返回 `turn_unavailable`。
保留规则见 [Turn Chain](agent-core.md#turn-chain-与-turn-reference)。

## External Route 后端

Web Search 仅支持 External Route 后端，绑定用途为 `web_search` 的 Route；`backend.route_id` 记录 Route 公开名称 `models.model_id`。
合格 Target 必须选择具备完整搜索能力的 [Vendor Plugin](vendor-plugins.md) 渠道与真实、非空的上游模型。
该用途不凭文本或图片输出模态判断，也不进入普通推理目录。

- 插件复用所选 Provider 的认证和连接，返回归一答案、引用与实际已知用量。
  基础链接列表不是完整报告；缺失用量不能伪造为零。
- 调用受请求取消、deadline、响应大小与终态校验约束。结果提交前可按 Route 策略对明确可重试的上游错误重试或切换 Target；
  取消、参数及权限错误不触发重试，提交后不重放。重试可能重复消费额度。
- Google grounding 的特定跳转来源在报告前通过 Web Access 解析为最终地址。同一结果中的重复地址复用解析；
  先检查数量、长度，沿用成功 Target 的代理快照、取消与时限。
  解析失败不发布原跳转地址，也不丢弃该来源后假报成功。
- 外部搜索不续接上游会话，即使上游支持续接标识；Web Fetch 独立选择自己的来源，不借用完整搜索 Route 抓页面。

## Web Fetch

Web Fetch 读取公开 HTTP(S) 资源。HTML 通常提取正文并转为 Markdown；JSON、XML 与纯文本读文本。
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
  `web_search_config` 拥有 Revision、启停与 External Route 绑定。
- 未绑定时配置页不自动选择、绑定或启用；Route 绑定显式保存，启停不会提交草稿。
- 已绑定 Search Route 即使停用也须先解绑才能改用途；解除绑定后自动停用 Web Search。
  External Search 不要求 Web Provider。
