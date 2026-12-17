# oh-my-pi v19.5.1 客户端扩展与压缩行为

调研日期：2026-12-12。依据 [oh-my-pi v19.5.1 对应提交](https://github.com/can1357/oh-my-pi/commit/1260b67459232c47a4bfacc979d95c929f6e3525) 的源码、文档及三家搜索服务的官方 API 文档。仅静态查阅，未运行客户端或请求服务。

## 扩展加载与模型目录

- 默认从当前工作目录的 `.omp/extensions` 和用户的 `~/.omp/agent/extensions` 发现扩展。项目目录不向上查找；用户目录随配置档案变化。`--no-extensions` 关闭自动发现，但显式 `-e/--extension`、`--hook` 仍加载。指定目录时，先看 `package.json` 的 `omp.extensions`（兼容 `pi.extensions`），再找 `index.ts`、`index.js`，最后扫描一层。[发现范围](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/extension-loading.md#L34-L45) · [显式加载](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/extension-loading.md#L110-L122) · [目录解析](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/extension-loading.md#L239-L250)
- `pi.registerProvider` 提供非空 `models` 时替换同名提供方的模型目录；仅提供 `baseUrl`、`headers` 时覆盖连接配置。静态和动态模型都按 `api`、`kind` 区分用途，例如 `openai-images` 对应图片模型。两者不兼容时，静态注册失败，动态发现则警告并丢弃该行。[注册语义](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/config/model-registry.ts#L5888-L5899) · [模型类型](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/extensions.md#L164-L170)
- `fetchDynamicModels(apiKey)` 接收解析后的密钥，未认证时为 `undefined`。SQLite 缓存按提供方名称区分；默认 `online-if-uncached` 策略复用成功的完整目录 2 小时，失败或不完整时 5 分钟后可重试。注册回调不意味着每次启动都重新请求目录。[回调与缓存键](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/config/model-registry.ts#L6563-L6573) · [刷新策略](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/config/model-registry.ts#L1828-L1843)
- [扩展模型输入类型](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/config/model-registry.ts#L6570-L6605)中，动态发现与静态注册使用相同的模型条目，包含 `compactionModel` 和 `remoteCompaction`，没有声明 `imageCountBudget`。不能据此假定 YAML 中所有字段经扩展注册都能生效。

## 同名工具与图片结果

- `web_search` 是原生内置工具。SDK 先保存原生实现，再用同名扩展工具覆盖注册表。若原生实现已加载，覆盖它的工具可通过 `ctx.invokeTool` 委托给该实现，不能借此调用其他工具。[内置注册](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/tools/registry.ts#L650) · [覆盖顺序](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/sdk.ts#L4377-L4401) · [委托限制](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/extensions.md#L956-L964)
- `generate_image` 是稍后按设置补入的自定义工具。仅在非受限会话、功能开启且显式工具列表未排除它时补入；若已有同名扩展则跳过。它不在前述原生实现快照中，因此同名扩展不能靠 `ctx.invokeTool` 调回这份实现。[SDK 补入条件及同名处理](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/sdk.ts#L4420-L4457)
- 受限会话默认不接纳扩展工具。`allowRestrictedExtensionTools: true` 只允许已绑定扩展注册工具及覆盖同名内置工具，不恢复自动发现、内联扩展或路径加载。初始激活仍须列入 `toolNames`，之后扩展可调用 `pi.setActiveTools`。[受限会话选项](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/sdk.ts#L1010-L1019)
- 自带 `generate_image` 在无图时抛错。成功时将图片从 Base64 解码，按 `omp-image-<内容哈希>.<扩展名>` 写入系统临时目录。`content` 先给出含绝对路径的文本，再逐张附上 `{ type: "image", data, mimeType }`；`details` 包含 `provider`、实际 `model`、`imageCount`、`imagePaths`、`responseText` 和 `usage`。[临时文件](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/utils/image-temp.ts#L4-L22) · [结果构造](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/tools/image-gen.ts#L186-L223)

## 压缩：先选方法，再选模型

1. `compaction.methodOrder` 默认依次为 `remote → snapcompact → handoff → shake → soft`。不可用或失败时继续尝试后续可用方法。普通手动 `/compact` 会在缺少 `soft` 时补上它；指定 `/compact <mode>` 则保留该模式的固定顺序。[默认顺序](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/compaction.md#L548) · [手动选择](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/session/session-maintenance.ts#L1753-L1807)
2. `compactionModel` 是每个模型的候选偏好，不切换会话模型，也不强制使用 `soft`。需要选摘要模型时，依次考虑配置目标、当前模型、聊天角色模型，最后再取一个尚未尝试且上下文窗口最大的模型。候选按提供方和模型 ID 去重，离线模式排除其他提供方。[字段含义](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/models.md#L348) · [候选构造](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/session/session-maintenance.ts#L4650-L4706)
3. `remote` 先尝试适用的原生压缩，再考虑自定义 `remoteEndpoint`。未配置该端点时，候选必须与当前模型同提供方且支持原生压缩；`anthropic-messages`、`bedrock-converse-stream` 还要求 API 和模型 ID 相同。因此跨提供方的 `compactionModel` 不会抢先执行原生压缩，原生失败也不等于立即改用它生成文本摘要。[远程路径](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/docs/compaction.md#L354-L361) · [原生约束](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/session/session-maintenance.ts#L227-L254) · [手动过滤](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/session/session-maintenance.ts#L1910-L1926) · [自动过滤](https://github.com/can1357/oh-my-pi/blob/1260b67459232c47a4bfacc979d95c929f6e3525/packages/coding-agent/src/session/session-maintenance.ts#L7333-L7340)

## 搜索 API 对照

| 官方接口 | 输入 | 返回语义 |
| --- | --- | --- |
| [Ollama `POST /api/web_search`](https://docs.ollama.com/capabilities/web-search) | `query`，可选 `max_results`（默认 5，最多 10） | `results[]` 列出网页标题、URL 和内容。 |
| [Exa `POST /answer`](https://docs.exa.ai/reference/answer) | `query` | 搜索后由模型生成 `answer`，`citations[]` 列出所用来源。 |
| [OpenAI Responses `web_search`](https://developers.openai.com/api/docs/guides/tools-web-search/#output-and-citations) | 在 `tools` 中声明 `{ "type": "web_search" }` | 执行搜索后，输出包含 `web_search_call` 和回答消息；`url_citation` 标注来源 URL、标题及引用位置。 |
