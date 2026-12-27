# OpenCode 免费模型获取方式研究

> **范围与证据等级**：本文以 `anomalyco/opencode` 仓库 `dev` 分支在 **2026-09-29** 读取的 commit `7945de208964a49300d7f770d1a71d078db9a4c4`（提交时间 2026-09-28T22:59:34Z）为源码证据；以 `opencode.ai/docs/zen/`（读取于 2026-09-29）和 `opencode.ai/legal/terms-of-service`（生效日期 2026-08-15）为官方文档证据；以公开 GitHub issue 与第三方桥接项目源码/README 为行为佐证。标记为「实测/社区观测」的内容来自第三方项目的实测记录，不是官方承诺；标记 [无法确认] 的内容无法从一手来源证实。本文不包含任何真实 token。

> 本文有三类证据：[2.4.2 官方 CLI 隔离采样与目录对照](#344-本仓库对齐更新2026-11-28opencode-242--bun-144)、早期版本实测及第三方报告。下文第 1 节是 2026-09 的历史结论，不能据此判断当前免费名单、额度或可用性。条款与数据使用限制见[第 7 节](#7-风险与合规)。

## 2026-12-26：OpenCode 2.6.7 隔离复采

[GitHub 最新正式版](https://github.com/anomalyco/opencode/releases/tag/v2.6.7)发布于 2026-12-22 10:06 UTC。Linux x64 归档 SHA-256 `528ca8f31e1260ac12e3a1898227637fec5254fd0286f0b56dbe740b8ba87217` 与发布摘要一致，运行版本为 2.6.7。未向 `opencode.ai` 发公网请求，更新 API 版本沿用前期盘点。两个独立 HOME、XDG 和工作区只启用 loopback，使用临时 CA、合成 SSE 和只读示例文件。下文历史章节的同名首部夹具已换为本次样本。

- [主请求](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.json)与[复采](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.repeat.json)均为 `big-pickle` 的 Chat Completions 流。与 2.4.2 对照，UA 更新为 `opencode/latest/2.6.7/cli`；[model-resolver.ts](https://github.com/anomalyco/opencode/blob/v2.6.7/packages/core/src/model-resolver.ts) 为官方 HTTPS 地址启用 gzip。插件只对 `https://opencode.ai` 推理声明 `Content-Encoding: gzip`，由宿主压缩。目录和自定义网关保留原编码。Responses 的实验性 Persistent 推理字段不属于这条路径。
- Bun 1.4.4 新连接 ALPN 为 `http/1.1`，JA4 `t13d1713h1_5b57614c22b0_7f527383e249`。SNI 长度随目标名变化，扩展顺序、密码套件、密钥组及签名算法未变，`bun-1-4-4` 仍为 revision 1。启用票据时复用会话会额外出现扩展 41，夹具禁用票据以比较全握手。历史六项观察中，TLS、UA、`ses_`、`read`、流式标志和包含工作目录的 `<env>` 均能在主请求中观察到；这不能证明服务端仍要求每一项。
- [多轮与分支](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.fork.json)：续聊回放推理内容、两个并行 `read` 和两条工具结果。`run --fork` 只轮换 `x-opencode-session-id`，其余亲和头和项目不变，回到父会话恢复原值。`session export --sanitize` 可导出 JSON；未验证 Markdown 导出。插件不把 CLI 本地分支等同于宿主换连接：epoch 0 保留原派生，epoch ≥1 用执行会话种子重新派生会话和项目，不直接发送 UUID。更新需重建并导入插件。

### 同一 TUI 会话回退后重发

[五次请求](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.rewind.json)来自同版 `opencode --standalone`，隔离网络中仅开放 loopback，临时 CA，关闭标题与摘要生成。`FIRST` 触发一次 `read` 和工具回传，回答后发送 `SECOND`。用 `/undo` 看到 `1 message reverted`，将回填的 `SECOND` 改为 `BRANCH` 重发。再用两次 `Ctrl+X u`（中间 `Ctrl+C` 清空回填），看到 `2 messages reverted`，把 `FIRST` 改为 `NEWROOT` 重发。

- 五次 `messages` 长度为 2、4、6、6、2。第三、四次只有末项不同：首轮 `reasoning_content`、`tool_calls`、关联结果和正文完全相同，第二轮问答未进入新分支。第五次只剩 system 和新 user。
- `x-opencode-session-id`、`x-opencode-session`、`x-session-id`、`x-session-affinity` 四者始终同值，项目不变。与 `run --fork` 不同，连 `x-opencode-session-id` 也不换。`traceparent` 与 `b3` 的 trace 和 span 一致；工具续发沿用 trace，每次新提示换 trace，每请求换 span。夹具用整数表示同值关系。无 cascade、trajectory 或 step 标签。
- 插件 `src/native_identity.rs` 在宿主会话与执行世代不变时保持上述会话头；裁剪由传入历史决定。这里没有测换连接或宿主重建会话。

## 1. 2026-09 的初始观察

1. **Zen 是 OpenCode 自营的 AI 网关**，按 token 计费（pay-as-you-go），同时维护一组**限时免费模型**。截至 2026-09-29 官方文档列出的免费模型为：`big-pickle`、`space-bunny-free`、`longcat-2.5-preview-free`、`mimo-v2.6-flash-free`、`mimo-v2.5-free`、`ling-3.0-flash-fin-free`、`nemotron-3-ultra-free`、`nemotron-3.5-lightning-free`、`muse-spark-1.3-contributor-free`、`jev-1.13-free`。官方明确说这些免费是 "for a limited time"，用于收集反馈/改进模型——本质是模型方或 OpenCode 补贴的推广期，部分免费模型的对话数据会被用于训练（Big Pickle、MiMo、Ling、Nemotron、Muse Spark Contributor 等，见 §6 隐私段）。
2. **免费模型匿名可访问**：不配置 Zen API key 时，opencode 客户端把 `apiKey` 写成字面量 `"public"` 发送；服务端对 `allowAnonymous` 模型跳过 key 校验，改用**客户端公网 IP** 做限流（Redis 计数、UTC 自然日重置、社区估计默认约 200 请求/天但真实数值在私有 secret 里）。
3. **但免费层有客户端身份门控**，且持续收紧：opencode 客户端请求时注入 `User-Agent: opencode/<version>`、`x-opencode-session`、`x-opencode-request`、`x-opencode-client`、`x-opencode-project` 等头；第三方实测（OmniRoute，2026-09-17~21）表明免费层执行四条件契约——`stream:true`、非空 tools（且 **tool 名字被按模型检查**，编造名字在部分模型被拒）、`ses_` 形状 session 头、`opencode/≥1.17` UA，缺一则 `403 FreeTierError`。此外 `opencode.ai/zen/*` 路径前有 Cloudflare WAF（1010 browser-signature 规则）会按 UA/TLS 指纹拦非浏览器签名客户端。
4. **市面上已有一整类「反代免费层」项目**：它们统一的做法是直接调 `https://opencode.ai/zen/v1`，注入 `Bearer public` + opencode UA + 伪造的 `x-opencode-*` 头，再对外暴露 OpenAI/Anthropic 兼容 API。代表项目：`12errh/zen-proxy`、`bigdata2211it-web/opencode-free-proxy`、`Maicon501a/opencode-zen-proxy`、`diegosouzapw/OmniRoute`（契约实现最完整）、`lumishoang/opencode-proxy`（OpenCode Go）、`PandaDecSt/opencodeProxy`、`thelabcorner/opencode-zen-fut-api`（额度研究）。
5. **合规风险明确**：ToS 要求「仅限本人内部使用、不得为第三方利益使用」，禁止多账号绕过限额、禁止自动化提取；OpenCode 保留随时中止服务的裁量权。匿名免费层走 IP 限流无需账号，因此「封号」主要体现为 IP/UA 维度封禁与门槛收紧，历史上已发生多轮（header 校验 → UA 门控 → session 头 → stream+tools 校验 → Cloudflare WAF）。

## 2. Zen 是什么、免费模型与付费机制

### 2.1 定位

官方文档原文：「OpenCode Zen is an AI gateway that gives you access to these models」——Zen 不是模型提供方，而是 OpenCode 团队 benchmark 过的一组「模型 × 上游供应商」组合的**网关/路由层**，对请求做格式归一（OpenAI chat/responses、Anthropic messages、Google generateContent、SystemOne）后转发给下游供应商并计费。来源：[opencode.ai/docs/zen](https://opencode.ai/docs/zen/)。

第三方逆向文档对服务端内部结构的重建（`ProviderHelper`/`OpenAIHelper`/`AnthropicHelper`/`OpenAICompatibleHelper`）与公开仓库 `packages/console/app/src/routes/zen/util/` 下的真实文件一致（`provider/openai.ts`、`provider/anthropic.ts`、`provider/openai-compatible.ts`、`provider/google.ts`、`provider/systemone.ts`、`handler.ts`），可交叉印证。来源：[Maicon501a/opencode-zen-proxy REVERSE_ENGINEERING.md](https://github.com/Maicon501a/opencode-zen-proxy/blob/main/docs/REVERSE_ENGINEERING.md)、[handler.ts @7945de2](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/handler.ts)。

### 2.2 Endpoint 与 API key

- 计费用户：在 `https://opencode.ai/auth` 登录（Zen 账号体系，workspace 概念），拿 API key；TUI 里 `/connect` 选 OpenCode Zen 粘贴 key，或直接用 `Authorization: Bearer <key>` 调 endpoint。来源：[opencode.ai/docs/zen](https://opencode.ai/docs/zen/)。
- 模型目录：`GET https://opencode.ai/zen/v1/models`。按模型走不同 endpoint：`/zen/v1/chat/completions`（OpenAI 兼容系）、`/zen/v1/responses`（GPT/Grok/Muse 系）、`/zen/v1/messages`（Claude 系）、`/zen/v1/models/<id>`（Gemini 系）、`/zen/v1/systemone`（Jev）。来源：同上。
- OpenCode Go（$10/月订阅档）走独立前缀 `https://opencode.ai/zen/go/v1`。来源：[opencode.ai/docs/go](https://opencode.ai/docs/go/)、[lumishoang/opencode-proxy 默认配置](https://github.com/lumishoang/opencode-proxy)。
- **历史上的 `api.opencode.ai`**：旧版本/社区材料中 Zen 曾用该主机名；当前官方文档全部指向 `opencode.ai/zen/...`，`api.opencode.ai` 已不是文档化入口（[无法确认] 官方是否发过正式迁移公告）。来源：[issue #39872](https://github.com/anomalyco/opencode/issues/39872)（该 issue 中讨论的是 Go 区域限制，主机名废弃为社区观察）。

### 2.3 免费模型是谁买单

官方没有逐模型说明出资方，但文档措辞给出机制：

- Big Pickle、Space Bunny 标为 **stealth model**（匿名打榜/试用模型）；
- MiMo、Ling、Nemotron、Muse Spark Contributor 等写明「the team is using this time to collect feedback and improve the model」，即**模型方以免费额度换反馈/数据**（Muse Spark Contributor Free 明确是「以折扣价换 Meta 训练数据授权」；Nemotron 免费端点走 NVIDIA API Trial Terms）。来源：[opencode.ai/docs/zen Privacy 与 free models 段](https://opencode.ai/docs/zen/)。

即：免费成本主要由上游模型方的推广/数据条款覆盖，OpenCode 承担网关与滥用防护成本（用 IP 限流与客户端门控控量）。

## 3. 访问条件与认证机制（源码层面）

### 3.1 客户端如何接入

`packages/opencode/src/provider/provider.ts` 中 `opencode` provider 的加载逻辑（[@7945de2 #L220-241](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/opencode/src/provider/provider.ts)）：

```ts
const ok = hasKey || Boolean(await dep.auth(input.id)) || config.provider?.["opencode"]?.options?.apiKey
if (!ok) {
  // 没有任何 Zen 凭据时：删掉所有收费模型，只留 cost.input === 0 的模型
  for (const [key, value] of Object.entries(input.models)) {
    if (value.cost.input === 0) continue
    delete input.models[key]
  }
}
return { autoload: ..., options: ok ? {} : { apiKey: "public" } }
```

即：**无 key 时客户端发 `Authorization: Bearer public`**，模型列表被裁剪到只剩免费模型。这一点也被 `Maicon501a/opencode-zen-proxy` 从二进制中提取的同一行代码独立证实（`options: hasKey ? {} : { apiKey: "public" }`）。来源：[README](https://github.com/Maicon501a/opencode-zen-proxy)。

请求侧头注入在 `packages/opencode/src/session/llm/request.ts`（[@7945de2 #L186-199](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/opencode/src/session/llm/request.ts)）：

```ts
// 仅当 providerID 以 "opencode" 开头时
headers: {
  "x-opencode-project": <project.id>,   // 有则
  "x-opencode-session": input.sessionID,
  "x-opencode-request": input.user.id,
  "x-opencode-client":  input.flags.client,
  "User-Agent": `opencode/${InstallationVersion}`,
}
```

非 opencode provider 则发 `x-session-affinity`/`X-Session-Id`。这是服务端识别「真 opencode 流量」的客户端侧实现。

### 3.2 服务端：`Bearer public` → 匿名 + IP 限流

`packages/console/app/src/routes/zen/util/handler.ts`（[@7945de2 #L120-150](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/handler.ts)）：

- `authorization` 头解析出的 key 等于 `"public"` 时被归一为 `undefined`（`zenApiKey = rawZenApiKey === "public" ? undefined : rawZenApiKey`）；
- `x-real-ip` 取为限流身份，IPv6 截断到前 4 个 hextet；
- 模型配置带 `allowAnonymous` 时走 `createIpRateLimiter`（IP 限流），否则走 `createKeyRateLimiter`（按 API key 限流）；
- **限流检查先于 `authenticate()` 与计费路径选择**——所以有 Zen 余额/Go 订阅的用户走免费模型同样会撞上 IP 池耗尽（社区有大量此类报告，见 §7）。

`authenticate()`（同文件 ~L695-700）：无 key 且 `modelInfo.allowAnonymous` → 直接放行（返回 undefined）；无 key 且非 anonymous 模型 → `AuthError missingApiKey`。key 存在时查 `KeyTable` 联表 workspace/billing/user/subscription，被 `isBlocked`、`isFlaggedByAnthropic`（claude-* 模型）、`isFlaggedByOpenAI`（gpt-* 模型）标记的 workspace 抛 `AuthError`——即**封禁机制存在于 workspace 维度**。

### 3.3 IP 限流算法（公开源码，高精度）

`packages/console/app/src/routes/zen/util/ipRateLimiter.ts`（[@7945de2](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/ipRateLimiter.ts)）：

- 配额值：`rateLimit ?? limits.dailyRequests`，两者都来自私有 secret（`ZEN_LIMITS`、`ZEN_MODELS1..30`），公开仓库**不含数值**；
- 桶键：默认模型 `YYYYMMDD`（UTC 自然日）；有模型级 `rateLimit` override 时为 `YYYYMMDD + modelId.substring(0,2)`——即**按模型 ID 前两个字符共享桶**（`ne` 会让两个 Nemotron 模型互相挤占）；
- 新 IP 宽限：lifetime 计数 < `dailyLimit*7` 的 IP 视为「新」，当天可消费 `dailyLimit*2`；override 模型不适用；
- 超限抛 `FreeUsageLimitError`，`Retry-After` = 距下一个 UTC 日界线的秒数；
- 计数粒度是**请求数**，不是 token 数（`incr` 每请求 +1）；
- 源码里留有被注释掉的 `checkHeaders` 校验（`limits.checkHeaders` 逐头比对），当前 `const headersExist = true` 恒真——提交历史中有 `zen: remove header check`（2026-04-05），说明**请求头校验曾在该层实施后被移除**（可能下沉到了私有层，见 §3.4）。

`Subscription.getFreeLimits()` 的 schema 为 `{ promoTokens, dailyRequests, dailyRequestsFallback, checkHeaders }`，值来自 `Resource.ZEN_LIMITS`（SST secret）；模型级 `rateLimit`/`allowAnonymous`/`trialProvider` 来自 `ZEN_MODELS1..30` 拼接的 secret。来源：[subscription.ts @7945de2](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/core/src/subscription.ts)、[model.ts @7945de2](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/core/src/model.ts)、[infra/console.ts](https://github.com/anomalyco/opencode/blob/dev/infra/console.ts)。

社区对默认 `dailyRequests` 的最佳估计是 **~200 请求/IP/UTC 天**（多篇 Reddit 实测 + FAQ 转述），但既然值在 secret 里，任何精确数字都不能从公开源码证明（置信度中）。来源：[thelabcorner/opencode-zen-fut-api RESEARCH.md](https://github.com/thelabcorner/opencode-zen-fut-api/blob/main/RESEARCH.md)。

### 3.4 客户端身份门控：UA、session 头、stream+tools、Cloudflare

公开源码中**找不到** `MissingSessionID`/`FreeTierError` 的抛出点——`routes/zen/` 下没有这两个错误类；结合 `handler.ts` 中 `console.*`/`inf.*` provider 前缀与新 inference 路由（`~/lib/inference-proxy.ts` 把请求转发到私有 `Resource.ConsoleMigration.inferenceUrl`），门控很可能已迁入**闭源 inference worker / Cloudflare 层**。[无法确认] 具体实现位置。可确认的实测行为：

- **UA 门控**（issue #42500，2026-08-14，实测）：匿名免费层只服务带 `User-Agent: opencode/<version>` 的请求；其它 OpenAI 兼容客户端（Cline/Roo/Continue/Aider）即使 `Bearer public` 也只得 `429 FreeUsageLimitError`；当时 `x-opencode-*` 头单独不能解锁。来源：[issue #42500](https://github.com/anomalyco/opencode/issues/42500)。
- **session 头**（zen-proxy README，实测）：随后缺 `x-opencode-session` 会返回 `400 MissingSessionID`；Go 付费档同样要求该头，但报错措辞不同——`400 MissingSessionID: "Request is missing x-opencode-session and cannot be routed efficiently"`（[issue #47763](https://github.com/anomalyco/opencode/issues/47763)，2026-09-07）。
- **stream+tools 校验**（zen-proxy README，实测）：免费层只接受「真实 agent 形态」的请求——`stream: true` 且 body 带真实 tool 定义；裸 curl/健康探测得 `403 FreeTierError`。详见 §3.4.1。
- **Cloudflare WAF**（issue #41320/#39374/#24284，实测）：`opencode.ai/zen/*` 前置 Cloudflare browser-signature 规则（error 1010），按 UA/TLS 指纹拦非 opencode 客户端；`codex-cli/*` UA 间歇性被 403，`Python-urllib` 直接 403，浏览器/curl UA 可通过。来源：[issue #41320](https://github.com/anomalyco/opencode/issues/41320)。

#### 3.4.1 历史第三方「客户端契约」观测（2026-09）

目前对门控最完整的公开实测来自 OmniRoute（一个自托管多渠道路由器）的 `open-sse/executors/opencodeFreeTierContract.ts` 与配套的 `opencodeRequestShape.ts`、`opencodeToolObservation.ts`。其文件头注释声明是 **2026-09-17~21 对线上 endpoint 在 3 个免费模型、Chat Completions 与 Responses 两个 surface 上的实测**。结论（来源：[opencodeFreeTierContract.ts](https://github.com/diegosouzapw/OmniRoute/blob/release/v3.8.51/open-sse/executors/opencodeFreeTierContract.ts)、[opencodeRequestShape.ts](https://github.com/diegosouzapw/OmniRoute/blob/release/v3.8.51/open-sse/executors/opencodeRequestShape.ts)、[opencodeToolObservation.ts](https://github.com/diegosouzapw/OmniRoute/blob/release/v3.8.51/open-sse/executors/opencodeToolObservation.ts)，均为第三方实测，非官方承诺）：

**四项硬性条件，缺一则 403 `FreeTierError`（"OpenCode's free tier can only be used from within OpenCode"）：**

1. **`stream: true`** —— body 必须流式；代理若收到客户端的非流式请求，需强制改写为流式并把 SSE 重组回 JSON（OmniRoute 的 `rebuildJsonFromForcedStream` 就是干这个的）。
2. **`tools` 数组非空** —— 但**有例外**：system prompt / `instructions` 里写明 "Never use tools" 的请求反而必须**不带** tools 才放行。即上游把「prompt 语义 ↔ tools 存在性」的一致性也纳入判定（OmniRoute 为此按 `provider|model|sha1(system prompt)` 做 shape 记忆与同请求双形态重放）。
3. **`x-opencode-session` 形状校验** —— 只查格式不查值：`ses_` + 12 hex + 14 base62（共 26 位后缀）；任意合规随机值可通过。zen-proxy 的实现是 `ses_` + 26 hex（`randomBytes(13).toString("hex")`），按客户端 IP 池化复用（[zen-proxy.mjs #L129-149](https://github.com/12errh/zen-proxy/blob/main/zen-proxy.mjs)）。
4. **`User-Agent: opencode/<version>`** —— 且版本号 ≥ 1.17；更旧的版本返回 **426 UpgradeRequired** 而非 403。

**tools 内容是按「名字」检查的，且规则按模型漂移、随时间变化：**

- 2026-09-18 实测：一个编造的工具名在 `big-pickle` 上被接受，但在 `nemotron-3.5-lightning-free` 和 `muse-spark-1.3-contributor-free` 上被拒——而 `big-pickle` 前一天刚接受过同名。
- 2026-09-21 实测：探索 agent 的 5 个真实工具名 `[glob, grep, read, webfetch, websearch]`（子集）在 `muse-spark-1.3-contributor-free` 上 11 次全拒——说明**不是简单「非空即过」**，而是要求声明中出现特定的（可能面向完整 opencode 工具集的）名字集合，且各模型阈值不同。
- 同一 body 数分钟内先拒后放的观测也存在（muse-spark，2026-09-18），说明判定含噪声/动态成分，不是静态白名单那么简单。
- `tool_choice` 只接受 `"auto"`：其它值返回 `400 invalid_request_error`（"only \"auto\" is supported for tool_choice"，2026-09-18 实测）。

**门控只作用于免费模型**：同 host 上的付费模型无 tools 请求会得到 `401 CreditsError` 而非 403。反过来，**付费 Go 面（`/zen/go/v1`）拒绝携带 tools 的请求**（"Endpoint is unavailable"，见 [issue #44300](https://github.com/anomalyco/opencode/issues/44300)、[#44382](https://github.com/anomalyco/opencode/issues/44382)）——两个 surface 的契约方向相反。

**opencode 客户端实际发送的工具集**（`packages/opencode/src/tool/registry.ts` + 各 `tool/*.ts` 的 `Tool.define` id）：`bash`（ShellTool，对外 id 固定为 bash）、`read`、`edit`、`write`、`glob`、`grep`、`task`、`todowrite`、`webfetch`、`websearch`、`question`、`plan_exit`、`lsp`、`apply_patch`、`skill`、`invalid`，外加 MCP/插件工具；按 agent/权限过滤（如启用 apply_patch 时去掉 edit/write）。tools 以**完整 JSON Schema**（AI SDK `inputSchema`，OpenAI 系模型强制 `strict: false`）随请求发送；`x-opencode-request` 头值为消息 id（`input.user.id` → `msg_*`）。来源：[registry.ts](https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/tool/registry.ts)、[llm/request.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/opencode/src/session/llm/request.ts)。

**公开源码中的位置**：`handler.ts`/`requestBody.ts`/`error.ts` 中**不存在** FreeTierError/MissingSessionID/tools 检查的任何代码；`handler.ts` 的提交历史里有连续的 `update inference headers` 与 `add client header replacement`（[commits](https://github.com/anomalyco/opencode/commits/dev/packages/console/app/src/routes/zen/util/handler.ts)），配合 `inference-proxy.ts` 把流量转向私有 `ConsoleMigration.inferenceUrl`，可确认该契约实施在**闭源 inference worker 层**，其具体判据（名字集合、prompt 一致性规则）[无法从一手源码确认]——以上全部依赖第三方实测，随时可变。

**对桥接实现的含义**（综合各项目做法）：UA 用 `opencode/<最新版本>`；session 头合成 `ses_`+随机后缀并按客户端粘住；`x-opencode-client: cli`、`x-opencode-request: msg_*`、`x-opencode-project` 一并携带；body 强制 `stream: true`；客户端已带 tools 时原样透传，没带时注入占位工具——OmniRoute 用 opencode 官方客户端同款的 `_noop` 占位名，并维护「哪个模型最近接受了哪些工具名」的观测表，被拒时把观测到的名字以空 parameters 形式追加进 tools 重放。zen-proxy 选择**不伪造** tool schema，直接把 FreeTierError 模型标记为 agent-only 交给真实 agent 流量验证。

**2026-09-16 起门控疑似下沉到 HTTP 层之下**：free-claude-code #1837 观测到头伪造（`x-opencode-session`/`x-opencode-client`/UA）整体失效，免费层改为要求「真实 OpenCode session」（[issue #1837](https://github.com/Alishahryar1/free-claude-code/issues/1837)）；issue #49621 的消除矩阵更激进——**逐字节重放真实客户端抓包请求（完整头序、官方 UA、真实 `ses_`/`msg_`、tools、stream）在 node/.NET/Python/Bun（含与官方完全相同的 Bun 1.3.14）上全部 403**，只有官方二进制本身返回 200。作者推断判别器在 HTTP 层之下：官方 build 的 TLS 握手指纹，或二进制内嵌的请求级秘密（[issue #49621](https://github.com/anomalyco/opencode/issues/49621)，closed，assignee fwang，无官方解释）。同期 opencode2api #19 报告自 2026-09-16 起免费模型全线 403/500 而官方客户端同 key 正常（[issue](https://github.com/6Kmfi6HP/opencode2api/issues/19)）。含义：§3.4.1 的 HTTP 层契约可能已变成**必要不充分**条件，纯 HTTP 栈桥接在 9 月中旬后大概率失效，剩下的可行路径是挂真实 `opencode serve` 会话（NeiP4n gist 的 opencode-llm-proxy 方案）或自带 key。

时间线（防护收紧）：早期仅 `Bearer public` + 无门控 → 服务端 `checkHeaders` 校验 → 2026-04-05 移除该层 header 校验（`zen: remove header check`）→ 2026-08 实测出现 UA 门控 → 之后增加 `x-opencode-session` 必填 → `stream:true`+tools 契约 + `tool_choice:"auto"` + UA≥1.17（§3.4.1）→ Cloudflare 1010 指纹拦截 → **2026-09-16~20 疑似 TLS/build 指纹或内嵌秘密，HTTP 层重放整体失效**。**这是快速演进的对抗面，桥接方案随时可能失效。**

#### 3.4.2 本仓库实测（2026-09-29，curl/schannel，Windows）

对 `opencode.ai/zen/v1` 直接探测（每个条件各 1 次请求，Bearer public）：

| 请求 | 结果 |
|---|---|
| `chat/completions` big-pickle，无任何 opencode 头、非流式、无 tools | `403 FreeTierError` |
| 同上 + 全套头（UA `opencode/1.18.31`、`x-opencode-session: ses_*`、client/request/project）+ `stream:true` + tools `[bash,read]` | **200**，正常 SSE 流式返回 |
| 同上但去掉 tools | `403 FreeTierError` |
| 同上但 `stream:false` | `403 FreeTierError` |
| `chat/completions` nemotron-3.5-lightning-free，全套头 + stream + tools `[bash,read]` | **200**（两个工具名即可，未触发按名拒绝） |
| `responses` muse-spark-1.3-contributor-free，全套头 + stream + tools `[bash]`（Responses 扁平 tools 形态） | `403 FreeTierError` |

结论：**契约门控当前在 `chat/completions` 面仍按 §3.4.1 生效，且满足后纯 HTTP 栈（非 Bun、非官方 TLS 指纹）可通过**——#49621 的「HTTP 层之下判别器」观测应限定于 `/responses` 面或 muse-spark 系模型；该面同契约仍 403，与 issue 一致。即可用性按 endpoint 分裂：`chat/completions` 系免费模型可桥接，`responses` 系（muse-spark 等）需要真实 opencode 会话或自带 key。

tools 检查对象的细化（同日实测，模型 big-pickle）：单工具 `bash`（完整 schema）→ 403；两工具 `[bash, read]`（完整 schema）→ 200；**两个编造名 + 完整 schema → 403**；两个真名裸声明（无 description/parameters）→ **400 invalid_request_error**。这些对照只覆盖完整 schema 与缺失 schema，不能据此推出空 `properties` 足够或上游不检查 schema 内容；后续 §3.4.3 的受控结果已排除该推断。

#### 3.4.3 本仓库回归修复（2026-10-15，官方 CLI 捕获与真实 Wasm）

本机官方 OpenCode `1.18.25` 在隔离 HOME／XDG／APPDATA、配置与工作目录下，以 `--pure`、禁分享、工具权限 ask、无 stdin 和合成提示运行。loopback 接收器捕获一次真实构造的请求后返回受控错误，未执行工具、未访问用户项目或账号。实际 UA 为 `opencode/1.18.25 ai-sdk/provider-utils/4.0.23 runtime/bun/1.3.14`，捕获工具包括 `bash/edit/glob/grep/read/skill/task/todowrite/webfetch/websearch/write`。

源码固定在该发行 commit [`cb7d8b2`](https://github.com/anomalyco/opencode/tree/cb7d8b2f5e44876ef98b661dc10590c915af3a9f)：[请求头与模型请求](https://github.com/anomalyco/opencode/blob/cb7d8b2f5e44876ef98b661dc10590c915af3a9f/packages/opencode/src/session/llm/request.ts)、[工具注册](https://github.com/anomalyco/opencode/blob/cb7d8b2f5e44876ef98b661dc10590c915af3a9f/packages/opencode/src/tool/registry.ts)、[标识编码](https://github.com/anomalyco/opencode/blob/cb7d8b2f5e44876ef98b661dc10590c915af3a9f/packages/schema/src/identifier.ts)。session 使用降序时间前缀，message 使用升序前缀：`timestamp_ms * 4096 + counter` 从 1 计数，session 取反，取低 48 位按大端输出 12 hex，再加 14 位 base62 随机尾部；不能用宿主 affinity 或 UUID 的前 26 hex 冒充。

之后的上游探测只使用合成提示、公开工具 schema 与字面量 `Bearer public`，不发送用户数据库、真实凭据或历史内容，不轮换出口，不重复重试同一失败条件。以下单变量对照使用当前 `/inference/v1/chat/completions`：

| 条件 | 实际结果 |
|---|---|
| 官方捕获的 body／headers，由 Python urllib 重放 | 200，SSE 完成并准确返回探测标记 |
| 在可接受请求中仅替换为 `1.19.0 / provider-utils 4.0.51` UA 组合 | 403 `FreeTierError` |
| 仅将 UA 内 OpenCode 版本改成 `1.19.0`，SDK 仍为 `4.0.23` | 403 `FreeTierError` |
| 仅将工具换成 `bash/read` 两项空 `properties` | 403 `FreeTierError` |
| 只保留 `bash/read`，使用实际输入 schema | 200 |
| 两个真名使用非空 `q:string` schema | 200 |
| 空 schema 仅补 description 或 `required:[]`／`additionalProperties:false` | 403 `FreeTierError` |
| 相同可接受工具 schema 仅改成两个自定义工具名 | 403 `FreeTierError` |
| 仅把 session 换成 UUID 前 26 hex | 403 `FreeTierError` |
| 仅把 request/message 换成 UUID 前 26 hex | 200 |
| 不带工具，system 明确禁止工具 | 403 `FreeTierError` |
| 原失败请求只更换 endpoint、移除禁令、补 `strict:false` 或补输出上限 | 均为 403 `FreeTierError` |

实际构建的 Stravia Wasm 在修复 UA、原生 ID 和输入 schema 后，旧 `/zen/v1` 请求仍返回 403；改用[当前官方文档](https://opencode.ai/v2/docs/console/models/)的 `/inference/v1` 后，`big-pickle` 返回 HTTP 200，完整 SSE 经宿主汇总后准确输出 `STRAVIA_ZEN_PROBE_OK`。该请求保留“补出的 bash/read 不可调用”系统指令，说明本次不必删除禁令或新增工具执行器，也不必改成 CLI Agent 后端。

私有门控无法从公开源码完整还原，上述成功也不能外推为全部模型、全部工具集或 Responses 面可用；Python 与 Wasm 的成功只排除了“本次 Chat 请求必须由官方二进制／TLS 才能通过”的解释。[维护者仍明确不支持其他 harness 使用免费层](https://github.com/anomalyco/opencode/issues/49621#issuecomment-5723383322)，社区方案（如已关闭的 [9router #4132](https://github.com/decolua/9router/pull/4132) 和 [OMP 同类故障](https://github.com/can1357/oh-my-pi/issues/12306)）只能作为历史线索，不能替代当前受控验证。

#### 3.4.4 本仓库对齐更新（2026-11-28，OpenCode `2.4.2` / Bun `1.4.4`）

上游主线已迁移至 v2（更新 API `https://opencode.ai/update/api/latest/cli/npm` 指向 `2.4.2`，tag commit `55b3550c77dcfbd4e5d63dad932d7e0c3f3b714a`；GitHub `/releases/latest` 仍停留在 v1 线的 `v1.19.6`）。本次从官方发布包校验 SHA-256（`452912288f934d1771bd5bd0d8611ba3a6adc3db3ac3333c37facf373770ba66`）解压 `opencode-linux-x64.tar.gz`，在 `unshare -r -n`（仅 loopback）、独立 `HOME`/`XDG`/`APPDATA`/`OPENCODE_CONFIG_DIR`/空工作目录、`OPENCODE_DISABLE_MODELS_FETCH=1`、`share: disabled`、`update: disable`、`automations: false`、`--standalone` 环境下执行两次独立抓包，并在完成后清理 `/tmp` 临时文件。两次抓包结果一致：

- **运行环境与 TLS 指纹**：内嵌运行时为 `Bun/1.4.4`。首包（无 TLS 1.3 PSK 续接扩展 `41`）ClientHello 携带 `X25519MLKEM768`（`4588`）+ `X25519`（`29`）key shares、13 个无 padding 扩展 `[0,23,65281,10,11,35,16,5,13,18,51,45,43]`，签名算法扩展为 11 项（较 Bun `1.4.2` 新增 `0x0807` ed25519 与 `0x0603` ecdsa_secp521r1_sha512），JA4 为 `t13d1713h1_5b57614c22b0_7f527383e249`，与仓库既有的 `bun-1-3-14`（Bun `1.3.14`）及 `bun`（Bun `1.4.2`）均不同。采样见[首轮](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.json)和[重复样本](../../backend/crates/stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.repeat.json)，出站形态由[插件](../../backend/crates/stravia-vendor-opencode-free/)维护。
- **端点与 HTTP 头**：默认 Chat Completions 入口迁至 `https://opencode.ai/inference/openai/v1`（`/chat/completions`）。`User-Agent` 变更为 `opencode/latest/2.4.2/cli`（对应 `packages/core/src/app.ts` 的 ``opencode/${channel}/${version}/${name}``，不再拼接 `ai-sdk/provider-utils` 与 `runtime/bun`）；移除 `x-opencode-request`；新增 `b3`、`traceparent`、40 位 hex `x-opencode-project`，并将同一降序时间戳 `ses_` 值同步写入 `x-opencode-session`、`x-opencode-session-id`、`x-session-affinity`、`x-session-id`（精确按 Bun Fetch 排序输出）。
- **请求体与内置工具**：`max_tokens` 改为 `max_completion_tokens`；默认省略 `tool_choice`（不再显式发 `"tool_choice": "auto"`）；内置工具 `bash` 改名为 `shell`（参数 `command` / `workdir` / `timeout` / `background`，`additionalProperties: false`，`strict: false`），`read` 必填字段由 `filePath` 改为 `path`（参数 `path` / `offset` / `limit`，`additionalProperties: false`，`strict: false`）。
- **公开模型目录与实测边界**：2026-11-28 匿名 `GET https://opencode.ai/inference/openai/v1/models`（与 `/inference/v1/models` 返回相同 139,449 字节）返回 HTTP 200，当前 10 个免费 chat 模型均为 `type: "chat"` + `api["chat-completions"].base_url = "https://opencode.ai/inference/openai/v1"` + 0 成本（`big-pickle`、`mimo-v2.6-flash-free`、`deepseek-v4.1-flash-free`、`iceman-free`、`beam-free`、`flint-40b-free`、`nemotron-3.5-super-vl-free`、`nemotron-3.5-lightning-free`、`hy4-flash-free`、`seaglass-alpha-free`），另有 `jev-1.13-free` 为 `type: "decision"`（`systemone` 协议）。`opencode-free` 的 `discover()` 现显式过滤非 `chat` 类型、缺 `chat-completions` 或非 0 价格项（缺省扩展字段时回退到后缀/`big-pickle` 判定）。同日直接调用官方 `@opencode/cli-linux-x64@2.4.2` 验证全部 10 个免费模型：9/10 返回 HTTP 200（`seaglass-alpha-free` 返回 `Model unavailable`）。经受控转发与单变量消融实测证实，`opencode.ai/inference/openai/v1/chat/completions` 对任一门控失败均**伪装返回 `HTTP 429 FreeUsageLimitError`**（而非 400/403），实际 6 项强制门控为：① Bun TLS 指纹（原样载荷改经 Python OpenSSL / `curl` 转发即被拒）；② 官方 `User-Agent: opencode/latest/2.4.2/cli`；③ 合法 `ses_` 格式的 `x-opencode-session` 或 `x-session-id`；④ `tools` 含 `read`；⑤ `stream: true`；⑥ `system`（或 `developer`）消息内包含 `<env>...Working directory:...</env>`，逐字符二分确认最短可接受系统提示词为 29 字节 `<env>Working directory:</env>`（缺冒号、小写或将 `Working directory:` 移出 `<env>...</env>` 均被拒）。`stravia-vendor-base` 的 `opencode` / `opencode-go` 已使用 `Stravia/<version>` UA、`/inference/openai/v1`、`/inference/go/openai/v1` 与 `x-opencode-session`，符合官方第三方 harness 规范且无需调整。

### 3.5 区域与其它限制

- 按 `cf-ipcountry` 类来源做模型级区域限制（`isModelCountryRestricted` → `RegionError`）；Go 档对 deepseek 系列要求 workspace 区域含 `cn` 的显式 opt-in（[issue #39872](https://github.com/anomalyco/opencode/issues/39872)）。
- 另有 trial-provider 限流（`trialLimiter`）、模型级 TPM/TPS 限流（`modelTpmLimiter`/`modelTpsLimiter`）、provider 预算追踪（`providerBudgetTracker`）、sticky provider（按 sessionId/workspaceID/IP 粘路由）。来源：[handler.ts @7945de2](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/handler.ts)。

## 4. 付费侧速查（对照）

| 机制 | 说明 | 来源 |
|---|---|---|
| 计费 | 按 1M token 计 input/output/cached，auto-reload（余额 < $5 充 $20，可关） | [docs/zen](https://opencode.ai/docs/zen/) |
| 限额 | workspace/成员级月度限额 | 同上 |
| BYOK | 可带自己的 OpenAI/Anthropic key，上游直接计费 | 同上；handler.ts `validateBilling` "byok" |
| Teams | workspace + admin/member 角色 + 模型开关（beta 期免费） | 同上 |
| Go 订阅 | $10/月，独立 `/zen/go/v1` 前缀，`modelList: "lite"` 路径 | [docs/go](https://opencode.ai/docs/go/)、handler.ts |

## 5. 市面第三方桥接/蹭用项目

| 项目 | 接入方式 | 状态/备注 |
|---|---|---|
| [12errh/zen-proxy](https://github.com/12errh/zen-proxy)（26★，MIT，单文件 `zen-proxy.mjs`） | 调 `opencode.ai/zen/v1`，注入 `Bearer public` + `User-Agent: opencode/<latest>`（自动跟踪 opencode release 更新 UA）+ 每客户端合成 `x-opencode-session`，转发真实客户端 IP；暴露 `/v1/chat/completions`、`/v1/models`、`/v1/responses`；带 dashboard、模型别名、429/5xx 自动 fallback、BYOK Zen key | 活跃（GitHub Action 每日同步免费模型清单）。作者即 issue #42500 提交者。明确声明**不伪造 tool schema 过 FreeTierError 门** |
| [bigdata2211it-web/opencode-free-proxy](https://github.com/bigdata2211it-web/opencode-free-proxy)（112★） | 同思路：逆向 opencode 二进制得到头集合 `Bearer public` + `User-Agent: opencode/1.15.0 ai-sdk/provider-utils/4.0.23 runtime/bun/1.3.13` + `x-opencode-client/request/session/project`；同时暴露 OpenAI + Anthropic 格式，本地 api-keys.json 鉴权 | 维护中；UA 串固定旧版，UA 收紧后可能需更新 |
| [Maicon501a/opencode-zen-proxy](https://github.com/Maicon501a/opencode-zen-proxy)（5★，MIT，Express） | keyless：直接转发到 Zen 并注入 `Bearer public`，剥 `opencode/` 前缀，透传 tools/stream；附详尽 [REVERSE_ENGINEERING.md](https://github.com/Maicon501a/opencode-zen-proxy/blob/main/docs/REVERSE_ENGINEERING.md)（2026-06-27） | README 写明其动机是绕过 `opencode serve` 本地代理层对 tool calls 的吞掉问题；未处理 UA/session 门控，在门控收紧后可能已部分失效 [无法确认当前可用性] |
| [lumishoang/opencode-proxy](https://github.com/lumishoang/opencode-proxy)（3★，MIT） | 面向 **OpenCode Go**（付费档）：用户自己的 `OPENCODE_GO_API_KEY` 调 `zen/go/v1`，代理成 OpenAI 格式给 OpenClaw；维护 session-id 缓存 | 非蹭免费层，是「自己的 key + 协议转换」，合规风险低 |
| [PandaDecSt/opencodeProxy](https://github.com/PandaDecSt/opencodeProxy)（1★，TS） | 免费模型 → OpenAI+Anthropic API，宣称 No API key required | 低 star，TECHNICAL.md 当前 404，细节 [无法确认] |
| [thelabcorner/opencode-zen-fut-api](https://github.com/thelabcorner/opencode-zen-fut-api) | 不是代理：从源码重建免费限流算法的**配额估算 API**，靠本地观测而非服务端查询 | 对限流机制最严谨的一手分析 |
| [diegosouzapw/OmniRoute](https://github.com/diegosouzapw/OmniRoute)（自托管多渠道路由器，`opencode` keyless provider） | 实现最完整的免费层契约：`open-sse/executors/opencode*.ts` 一系列模块负责 UA/session 头、`stream:true` 强制+SSE→JSON 重组、`_noop` 占位工具注入、「模型→已接受工具名」观测表与 bare/tools 双形态重放 | 维护活跃；其代码注释是目前公开渠道中对门控最细粒度的实测记录（见 §3.4.1） |
| [GuJi08233/opencode-free-gate](https://github.com/GuJi08233/opencode-free-gate)（13★，Go，Docker） | 全套 opencode 头 + **公共代理池轮换出口 IP** 规避按 IP 日配额（rendezvous 哈希粘会话），另有 ZenProxy relay（zenproxy.top）付费回退层；暴露 OpenAI/Anthropic/Codex 三协议，仅展示 `-free` 模型 + big-pickle | 维护中；IP 池轮换直接对应 §3.3 的 IP 限流，属多出口绕过，ToS 风险更高 |
| [opencode-llm-proxy](https://www.npmjs.com/package/opencode-llm-proxy)（npm 包）+ `opencode serve` | 不伪造客户端：本地跑真实 `opencode serve`（即有真实会话与官方 TLS 栈），用 `@opencode-ai/sdk` 驱动它，对外暴露 OpenAI 兼容 `/v1/chat/completions` | 对 §3.4.2 中 responses 面级别的指纹门控最鲁棒；NeiP4n gist 验证方案（2026-09-12） |
| `s12ryt/s12ryt-oc2api` | 声称直调 Zen 转 OpenAI Chat/Responses + Anthropic Messages | 仓库当前 404（已删除/改名/隐藏） |
| tungcorn/CLIProxyAPI 等 fork | 针对 OpenCode Zen 的 DeepSeek 推理模型做兼容优化（reasoning 字段） | 属「客户端侧兼容」，不是匿名桥接 |
| one-api/new-api | [无法确认] 官方渠道；社区做法是把 Zen 当普通 OpenAI-compatible 渠道 + 自备 key 或经上述代理 | — |

共同技术栈：Zen 本身就是 OpenAI 兼容 API，「桥接」的核心不是协议转换而是**身份伪装**：`Bearer public` + opencode UA + `x-opencode-session`/`x-opencode-client`/`x-opencode-request`/`x-opencode-project`，以及近来要求的 `stream:true`+tools 请求形态与可通过 Cloudflare 1010 的客户端指纹。

## 6. 隐私代价（为什么免费）

官方文档明示的例外条款（数据可能被用于训练）：Big Pickle、MiMo-V2.5/V2.6-Flash Free、Ling 3.0 Flash Fin Free、Nemotron 3 Ultra / 3.5 Lightning Free（NVIDIA API Trial Terms，明确「do not submit personal or confidential data」）、Muse Spark 1.3 Contributor Free（以价换 Meta 训练授权）；Space Bunny、LongCat 宣称 zero-retention。来源：[docs/zen Privacy](https://opencode.ai/docs/zen/)。

## 7. 风险与合规

### 7.1 ToS（生效 2026-08-15）

直接相关的条款（[opencode.ai/legal/terms-of-service](https://opencode.ai/legal/terms-of-service)）：

- 「only use the Services for your own internal use, and not on behalf of or for the benefit of any third party」——**把免费层反代出去服务他人**直接触碰此条；本地自用桥接是灰区；
- 禁止「accounts in bulk / multiple accounts to circumvent usage limits, access restrictions, billing obligations…」——多账号/多 IP 池放大免费额度明确违规；
- 禁止「automatically or programmatically extracts data or Output」「crawls/scrapes」「processes that run while you are not logged in」「unreasonable load」；
- 禁止「decompiles, reverse engineers… of the Services」——注意：opencode **开源客户端本身**按仓库 license 管，但 Zen 托管服务的逆向在禁止之列；
- 违约即可被终止访问，OpenCode 有单方裁量权；且有仲裁+集体诉讼弃权条款。

### 7.2 封禁/对抗机制史

- workspace 级封禁：`isBlocked`、`is_flagged_by_anthropic/openai`（见 §3.2），曾有用户因第三方 agent（hermes 等）流量被上游标记的社区报告（[reddit 讨论](https://www.reddit.com/r/opencodeCLI/comments/1w43z9q/)，二手线索，具体判据 [无法确认]）；
- 匿名层的「封禁」是 IP/指纹维度：IP 日配额耗尽（429 + Retry-After 至 UTC 零点）、UA/session/agent 形态门控（400/403）、Cloudflare 1010 指纹拦截；
- 2026-08-12 前后免费额度明显收紧（多 issue/reddit 报告同一 IP 上部分模型单独 429，符合 `rateLimit` per-模型 override 机制）。来源：[RESEARCH.md §6](https://github.com/thelabcorner/opencode-zen-fut-api/blob/main/RESEARCH.md)、[issue #42074](https://github.com/anomalyco/opencode/issues/42074)、[#42977](https://github.com/anomalyco/opencode/issues/42977)；
- 官方态度：issue #42500 直接询问「免费层是否可对第三方客户端开放」，截至读取时 **closed 且无官方人工回复**（仅 bot 标重复）——即官方未认可该用法，门控持续存在即答案。

### 7.3 稳定性风险结论

免费层是推广性质的共享池：模型名单月级别轮换（历史上的 grok-code-fast-1、code-supernova、qwen3-coder、minimax-m2 系已陆续退出或转付费），配额数值在私有 secret 中可随时改，门控规则在闭源层快速演进。**任何建立在匿名免费层上的接入都应视为易碎的临时方案**，对 Stravia 而言更稳妥的路径是：用户自带 Zen key（BYOK，文档化的正常用法）或 Go 订阅 key，把匿名免费层仅作为 fallback/试用通道并明确标注 ToS 风险。

### 7.4 证据适用范围

公开目录只证明采样时有相应记录，不保证模型此刻接受推理请求。官方客户端、第三方代理和 Stravia 插件的验证结果不能互换。插件的[离线契约](../../backend/crates/stravia-vendor-opencode-free/tests/contract.rs)和[宿主验收](../../backend/crates/stravia-admin/src/vendor_auxiliary_tests/cli_shape_acceptance_tests/opencode_shape_acceptance_tests.rs)只覆盖本地可复现的请求与响应行为。接入限制见[插件设计](../design/vendor-plugins.md#opencode-free--opencode-free)。

## 附：主要来源

- 官方：[Zen 文档](https://opencode.ai/docs/zen/)、[ToS](https://opencode.ai/legal/terms-of-service)、[Go 文档](https://opencode.ai/docs/go/)
- 源码（dev@7945de2）：[provider.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/opencode/src/provider/provider.ts)、[llm/request.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/opencode/src/session/llm/request.ts)、[zen/util/handler.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/handler.ts)、[ipRateLimiter.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/app/src/routes/zen/util/ipRateLimiter.ts)、[subscription.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/core/src/subscription.ts)、[model.ts](https://github.com/anomalyco/opencode/blob/7945de208964a49300d7f770d1a71d078db9a4c4/packages/console/core/src/model.ts)、[inference-proxy.ts](https://github.com/anomalyco/opencode/blob/dev/packages/console/app/src/lib/inference-proxy.ts)
- Issues：[#42500 UA 门控](https://github.com/anomalyco/opencode/issues/42500)、[#41320 Cloudflare 1010](https://github.com/anomalyco/opencode/issues/41320)、[#39872 Go 区域限制](https://github.com/anomalyco/opencode/issues/39872)、[#47763 MissingSessionID](https://github.com/anomalyco/opencode/issues/47763)、[#44300](https://github.com/anomalyco/opencode/issues/44300)/[#44382](https://github.com/anomalyco/opencode/issues/44382)（Go 面带 tools 被拒）
- 第三方：[12errh/zen-proxy](https://github.com/12errh/zen-proxy)、[bigdata2211it-web/opencode-free-proxy](https://github.com/bigdata2211it-web/opencode-free-proxy)、[Maicon501a/opencode-zen-proxy](https://github.com/Maicon501a/opencode-zen-proxy)（含 [REVERSE_ENGINEERING.md](https://github.com/Maicon501a/opencode-zen-proxy/blob/main/docs/REVERSE_ENGINEERING.md)）、[lumishoang/opencode-proxy](https://github.com/lumishoang/opencode-proxy)、[thelabcorner/opencode-zen-fut-api](https://github.com/thelabcorner/opencode-zen-fut-api)、[PandaDecSt/opencodeProxy](https://github.com/PandaDecSt/opencodeProxy)
