# 媒体生成

媒体生成支持文本生图、参考图编辑与语音合成。公开工具的 wire name 是 `StraviaGenerate`；调用方通过顶层 `type` 与 `model` 选择生成类型和对外 Route ID。
显式调用、CLI 与自动暴露见[平台能力门禁与透明注入](agent-core.md#平台能力门禁与透明注入)；
有界等待及后台状态查询见[工具执行交接](agent-core.md#工具执行交接)。

## 工具输入

```json
{
  "type": "image",
  "model": "image-quality",
  "input": {
    "prompt": "保留参考图中的小屋，把背景改为雪山",
    "aspect_ratio": "16:9",
    "resolution": "2K",
    "reference_images": ["stravia://artifacts/<artifact-id>"]
  }
}
```

| 字段 | 规则 |
| --- | --- |
| `type` | 必填，接受 `image` 或 `speech`。 |
| `model` | 必填，精确匹配对应类型的公开 Route ID，区分大小写；不接受展示名、内部数据库 ID 或 Provider Model ID。 |
| `input.prompt` | 必填非空白。 |
| `input.aspect_ratio` | 可选，`1:1`、`3:4`、`4:3`、`9:16`、`16:9`。 |
| `input.resolution` | 可选，`1K`、`2K`、`4K`。 |
| `input.reference_images` | 顺序对应「图 1、图 2……」；数量取决于所选 Route 的模型。省略或空数组表示文生图。 |

拒绝未知字段；不接受调用方指定 provider、Target、count、action 或历史图片索引。`model` 不可省略、为空白或为 `null`，没有默认模型；失效时不跨 Route 兜底。
尺寸档位只是偏好，映射由所选适配器决定，可能近似或使用供应商默认值。
每次成功只返回一张图片，不能静默截断参考图或忽略它们改做文生图。

工具描述按类型列出当前项目有权访问的可用模型 ID，例如 `image: "image-fast", "image-quality"`、`speech: "speech-natural"`。描述与 schema 来自同一候选清单，`model` 枚举使用公开 ID；执行前重新校验启停、用途、权限与目标能力。关闭或没有可用模型的类型不作为可调用能力宣传。

语音调用同样要求顶层 `model`，`input` 接受非空 `text`（最多 4096 字符）、可选 `voice`、`instructions`（最多 4096 字符）、`speed`（0.25–4.0）和 `format`（`mp3`、`wav`、`opus`、`flac`）。省略音色采用目标默认音色，不允许无头 `pcm` 进入持久化 Artifact。返回 `path`、`mime_type`、`size`、实际 `media.duration_ms`、`voice_used` 与 `download_url`。

## 图片输入与产物

接受不带选择器的所属 Principal Artifact 引用或公网 HTTP(S) 图片 URL。参考图只支持 JPEG、PNG、WebP，每张最多 32 MiB、25 百万像素，单边不超过 8,192 像素；工具的参考图合计最多 160 MiB，供应商可有更严限制。
不接受客户端路径或 inline base64；本地文件走 [Artifact 上传](agent-core.md#artifact-与单请求上传)。
公网输入先安全收存并校验，不透传原始 URL；上游不接收 `stravia://` 引用。

成功前验证图片并完整收存到当前 Principal。结果包含：

- `path`：稳定、可复用的 `stravia://artifacts/<id>`。
- `mime_type` 与 `size`：实际格式和字节数。
- `media.width` 与 `media.height`：解码所得实际像素，不以请求参数代填。
- `download_url`：15 分钟 bearer 下载链接，不是文件身份，不另返回 `expires_at`。

工具结果的链接始终从已配置完整 `client_base_url` 通过平台读取，即使启用 S3 直连也不改用外部地址。
生成前校验该入口。展示用 `![图片描述](download_url)`，不向用户或任何客户端输出 `stravia://` 内部引用（包括正文、Markdown 链接、title 或 alt）；
`path` 仅留在工具参数/历史恢复中供参考图复用或通过 `StraviaRead`（`<path>:download`）取得新链接，不重新生成。后台查询原样返回链接，不自动续签。

产物已保存但链接签发失败时，返回 `artifact_download_failed` 并携带 `artifact` 的路径、MIME、大小和像素规格；
保留产物，不重跑上游。文件和签名授权的生命周期见 [Artifact 契约](agent-core.md#artifact-与单请求上传)。

## Route 与 Provider 接入

管理员在「高级功能 → 媒体生成」分别启停图片和语音生成，只读查看自动派生的可用模型。图片使用已启用、有合法 Target 的 `image_generation` Route，语音使用 `audio_speech` Route；工具再按当前项目模型访问范围过滤。
Route 的 `purpose` 是单一用途，不和 `inference`（对话推理）或 `web_search`（联网搜索）混用。
媒体生成不再保存 Route 绑定、默认模型或额外白名单，不再因此阻止路由用途修改或删除。符合条件的新 Route 自动进入候选；“可用”是配置和能力校验结果，不保证上游当前没有余额、容量或网络问题。

- 图片输出资格按 Provider Model 的原始登记判定。缺失、空输出集合、仅有图片输入都不等于图片输出；
  强制可用不能绕过资格。候选查询和执行前均校验。
- 一个图片 Route 可混合文本输入与支持参考图的模型。带参考图时只调度明确登记图片输入且支持该张数的 Target；
  插件按模型声明上限，未声明的模型最多 5 张，不设统一张数上限。若 Route 内没有模型支持该张数，返回 `reference_image_limit_exceeded`，不会截断，也不会改走别的 Route。资格在重新选路与发送前复验，不依据旧附件标志。
- 输出模态漂移时保留 Target，排除失配项，兼容目标仍可执行。
  适配器能力与输出登记分开校验：其他适配器不兼容不能静默跳过，禁用项不参与运行态适配器检查。
- 没有可执行目标时在上游发送前失败。`media_generation_targets_purpose_mismatch` 指向登记或 Target 失配，不是启用状态错误。
- 合格 Target 使用同一套优先级、均衡/延迟偏好、冷却、重试和切换规则。原生、托管、文生图与图生图不各排优先级；
  独立生成不建立 Continuation 或 Affinity。

管理创建 Route 时显式提交用途，表单默认对话推理。仅一键接入可在创建时按推理、图片、搜索顺序推断首个合格用途；
显式绑定只向既有 Route 添加 Target，缺失返回 `ROUTE_NOT_FOUND`。切换用途前须校验所有保留的 Target，包括禁用项；
可同次替换失配项，不自动删除绑定。

**既有 Route 的用途。** SQLite 与 PostgreSQL 的 `0022_default_existing_routes_to_text.sql` 仅把未配置输出的历史 Route 回填为文字，保留明确选择的文字或图片；
`0057_route_purpose.sql` 分别映射为 `inference` 与 `image_generation`。原 Route、Target、启用状态、调度设置及图片绑定保留；
外部搜索使用独立复制的 `web_search` Route，不改写原目标用途。原先不具备输出资格的搜索目标在副本中保持不可调度。
升级时移除旧媒体生成配置中的 Route 绑定，保留全局和项目级各类型启停状态；既有 Route 与 Target 不受影响。
通用的备份与耐久规则见[升级迁移原则](data-layout-performance.md#升级迁移原则与约束)。

[Vendor Plugin](vendor-plugins.md) 拥有发现、上游参数与结果解析，宿主拥有工具、权限、输入处理和产物。
同步只更新未固定的规格；目录能力、当前账号授权与实际生成成功是三件事。
更新后失去能力的 Route 退出可用模型清单，Route 与 Target 保留供修复，不自动替换调用方所选模型。

### Codex OAuth

复用 Route 所选 Codex Provider 账号和连接，对齐官方 Codex CLI 0.172.0 的 `ImagesClient` 契约：
按参考图有无分别调用 `POST {base_url}/images/generations` 与 `POST {base_url}/images/edits`（非流式 JSON，单图 `b64_json` 返回，不走 `/responses` 托管工具）；
参考图上限 5 张，以有序 `images: [{"image_url": "data:..."}]` 发送，`aspect_ratio` 映射到 `size`（缺省 `auto`），`resolution` 映射到 `quality`（缺省 `auto`），`background` 固定为 `opaque`。
携带与 CLI 一致的请求头（`version`、`x-codex-image-turn-id`、`x-codex-turn-metadata`、Bearer OAuth 与 `chatgpt-account-id`），响应支持 PNG / WebP / JPEG 校验与 32 MiB 上限，并提取 `generation_id`（回退 `x-codex-imagegen-request-id`）与 `usage`。

同步 `/models` 时，聊天模型保留真实文字能力（不从视觉输入或型号名推断图片能力）；
仅当 OAuth JWT 声明明确为非 `free` 订阅计划时，补充注册 Codex CLI 内置专用图片模型 `gpt-image-2`（仅 `media_image`，输入 `text` + `image`，输出 `image`）；
`free` 计划不注册该模型，且执行期直接返回 `unsupported`（避免触发上游 403 误伤有效凭据）。

### Antigravity

从账号 `fetchAvailableModels.imageGenerationModelIds` 发现能力，解析已声明的废弃 ID 重定向并过滤禁用项。
使用真实模型 selector，不按推理档位折叠、猜测图片输入或取广告列表首项。相同 ID 的真实文字能力保留。

复用 OAuth、project 和连接。`POST /v1internal:generateContent` 使用定长 JSON，`requestType: image_gen`，提示词在有序 `inlineData` 参考图之前，`candidateCount: 1`；
缺省 `aspectRatio: "1:1"`，显式档位映射为 `imageSize`。不加 SSE、system 指令或 `responseModalities`。
响应必须以 `STOP` 完成且恰有一张有效 `inlineData` 图片，解码上限 32 MiB。

### MiniMax

内置 `base` 的普通国际/中国区和 Coding Plan Profile 共用此适配器。同步读取官方[文生图](https://platform.minimax.io/docs/api-reference/image/generation/api/h3-image-generations.json)和[参考图编辑](https://platform.minimax.io/docs/api-reference/image/generation/api/h3-image-edits.json) OpenAPI（中国区使用对应文档域），仅沿已实现 request schema 读取 `model.enum`。
编辑枚举只为已发现同型号增加图片输入。两份 schema 都必须成功；
失败保留上次库存，不伪报同步成功。

按参考图有无选择 `/v1/images/generations` 或 `/v1/images/edits`，固定单图非流式 base64 返回；
`aspect_ratio` 直接映射，分辨率映射到 `area`，参考图用有序 data URI。官方区服使用对应图片域，自定义基址保留部署前缀。
上游可等待最长 600 秒，仍受平台时限约束。

Plan 使用订阅额度和已有 Credits，按量 Key 使用账户余额。图片本身受周额度限制；
若开启五小时 Provider 级守护，耗尽仍会连带暂停同连接图片 Target，见[额度守护决策](../adr/0078-suspend-provider-routing-on-guarded-allowance-exhaustion.md)。

### 火山引擎 / BytePlus

内置 `base` 的标准 Ark 与 BytePlus 通过 `GET {base}/models` 的图片输出、接口或领域声明发现图片模型，以明确图片输入或 `image_to_image` 判定编辑资格。
Agent/Token Plan 尝试 `/api/plan/v3/models`，404 时保留目录已声明或人工登记的资格；
Coding Plan 不广告未开放的图片操作。

生成和编辑统一请求 `{normalized_base}/images/generations`，Plan 规范化到 `/api/plan/v3`，自定义前缀保留。
固定 `response_format: "b64_json"`；比例和档位近似映射为 `size`，参考图通过 `image` 传单字符串或数组（适配器单张 30 MiB、整包 64 MiB）。
32 MiB 响应上限；缺少 `output_format` 时按 PNG/JPEG/WebP 字节头识别，再由宿主解码校验。

### 阿里云百炼 / DashScope

内置 `base` 的标准国际/中国区和 Token Plan 支持同步图片接口，Coding Plan 不声明此能力。
目录 `GET {api_root}/api/v1/models` 根据 `IG`、Image 输出和 Text 输入发现候选，Image 输入登记编辑能力；
排除旧异步或已下线模型。Token Plan 缺少 Key 或 404 时保留目录已声明及人工登记的条目。

文生图和编辑共用 `/api/v1/services/aigc/multimodal-generation/generation`。参考图先于提示词，以 data URI 放入 `input.messages[0].content`；
适配器单张限 20 MiB、整包 64 MiB。尺寸按型号映射 `宽*高`；
Wan 2.7 仅指定分辨率时传档位，`wan2.7-image-pro` 的 4K 仅限文生图。

接受单张 Data URL 或符合插件白名单的临时 OSS 结果；后者用无凭据 GET，限制 32 MiB 并验证实际格式。
不会把任意返回 URL 当作可信下载地址。

## 失败、重试与额度

Route 只按既有可重试错误策略重试或切换。参数错误、参考图读取/收存失败和取消不归类为上游可重试错误；
产物收存或链接失败不为恢复本地写入重跑生成。响应没有恰好一张有效图片，或收存失败，均不能报告成功。

上游错误按内容审核、配额、限流、参数/模型等类型处理，明确拒绝不作为断流盲目重试。
Antigravity 只给明确政策 `finishMessage` 的拒绝也归类为 `ContentFiltered`，不切换或计入共享健康失败。
公开错误保留已脱敏的可解释原因，认证及 HTTP 401/403 只给安全摘要。

取消和超时只约束本地执行，不保证上游停止或不计费；重试及同样输入再次调用可重复生成、扣余额或消耗套餐额度，不保证恰好一次。只记录上游明确给出的使用量。

## 管理面

`GET/PUT /api/v1/media-generation/config` 读写 `{image:{enabled},speech:{enabled}}`；项目覆写使用相同的子类型配置。`GET /api/v1/media-generation/eligible-routes?kind=image|speech` 返回 `{id,name}` 候选，`id` 为公开 Route ID。

配置页保留各类型启停开关，模型区域为只读列表，展示名称和模型 ID，不提供选择、绑定或解绑。启停即时保存；失败恢复服务器确认值并就地显示原因。图片和语音保存串行合并，避免完整配置相互覆盖。

没有候选时展示缺失条件与模型管理入口；加载失败与空清单分开表达，不能将资源总数视为可用数量。配置失效仍允许关闭对应类型。

配置完成不发送测试请求，管理员没有独立的生成、上传、预览或图库入口。实测生成会消耗上游额度；
保存配置、能力启用和请求成功是不同事实。

## 客户端直连 API

标准直连 API 已通过 `model` 或路径模型 ID 选路，不依赖工具启停配置；本次工具模型选择不改变其现有授权范围，不新增平行 `/generate` 端点。

除内置 Agent 工具 `StraviaGenerate` 外，网关向持有有效 API Key 且对该 `image_generation` Route 具备访问权限的客户端直接暴露标准生图协议，共享底层路由调度、资格过滤、故障转移、观测与计费管线：

| 协议 | 端点 | 鉴权 |
| --- | --- | --- |
| OpenAI 文生图 | `POST /v1/images/generations`（JSON） | `Authorization: Bearer <key>` |
| OpenAI 图生图 / 编辑 | `POST /v1/images/edits`（`multipart/form-data` 或 JSON data URI / base64） | `Authorization: Bearer <key>` |
| Google Gemini 生图 | `POST /v1beta/models/{model}:generateContent` 与 `:streamGenerateContent` | `x-goog-api-key`、`?key=` 或 Bearer |

- **模型列表**：`GET /v1/models` 向有权访问的 API Key 列出启用的 `image_generation` Route，并附 `stravia.purpose = "image_generation"`。关闭项目生图工具不会隐藏这些路由；只有同时通过项目开关与目标资格校验的条目才带 `stravia.capabilities.image_generation_tool = true`，插件仅从这些条目注册生图工具。详见[客户端模型目录](open-responses.md#客户端模型目录)。直连客户端按 `model` 选中对应的 `image_generation` Route，若目标 Route 不是 `image_generation` 则在发往上游前返回 `400`。
- **OpenAI 端点契约**：
  - 支持 `size`（`auto` 或 `WxH`，映射为平台 `aspect_ratio` / `resolution`）、可选扩展字段 `aspect_ratio` / `resolution`、`n`（1–10，默认 1；`n > 1` 以有界并发多次调用上游，首错即取消其余并发调用并按序返回）及 `response_format`（`b64_json` 默认，或 `url`）。
  - `response_format: "url"` 将生成图片收存到当前 Principal 的 `ArtifactStore`，并签发 15 分钟有效 `download_url`（需已配置 `client_base_url`，生成前校验）。
  - `/v1/images/edits` 支持 `image` / `image[]` 多图上传及 JSON `image` / `images`；参考图为 JPEG/PNG/WebP、单张 ≤ 32 MiB、≤ 25 MP、单边 ≤ 8,192 像素。张数沿用 Route 的模型限制，不兼容时返回 `400 reference_image_limit_exceeded`。请求体预算独立于张数。传入 `mask` 返回 `400 unsupported_parameter`，不静默忽略；`quality` / `style` / `user` 等通用字段接受兼容。
- **Gemini 端点契约**：
  - 复用 `/v1beta/models/{model}:generateContent` 与 `:streamGenerateContent`；按 `model` 查找 Route 用途，`image_generation` 分流到生图执行器，`inference` 维持原对话管线不变。
  - 按顺序收集全部 `contents[].parts[]` 中的 `inlineData` 作为参考图，不兼容 Route 内模型张数时返回 `400 INVALID_ARGUMENT`。支持多轮连续改图、`generationConfig.candidateCount`（1–10）、`imageConfig.aspectRatio` 与 `imageConfig.imageSize`。
  - `:streamGenerateContent` 在生成完成后以单帧 SSE（`data: <GenerateContentResponse>\n\n`）返回，兼容固定走流式端点的 Gemini SDK。
