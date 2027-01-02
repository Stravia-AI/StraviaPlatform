# Vendor Wasm 插件

所有模型 Vendor 通过同一套 Wasm Component 执行。Core 拥有客户端协议、权限、调度、历史和持久化；插件拥有所选供应商的上游流程及编解码。

本文说明运行时契约；来源认证、安装、更新、恢复和卸载见[插件市场与分发](plugin-marketplace.md)。

## Vendor 身份与信任边界

### 执行身份与目录身份

一个插件提供一个稳定的 `vendor_id`，不由 npm、目录或协议命名决定。
`base` 是唯一 `fallback` Vendor，可声明多个不同 Provider Profile；`dedicated` 必须恰有一个 Profile，且 `provider_id` 等于 `vendor_id`。
`provider_id` 决定执行 Profile，`catalog_id` 只关联目录；两者都不是已保存连接的 UUID。见 [ADR-0067](../adr/0067-separate-vendor-identity-from-package-and-protocol.md) 与 [ADR-0070](../adr/0070-run-all-model-vendors-as-wasm-plugins.md)。

专属 Profile 整体拥有其身份下的全部连接、channel 和操作。缺包、加载失败、能力不支持或执行失败时明确失败，**不得回退到 `base`**，也不合并声明、权限或实现。
普通 OpenAI、Anthropic 与 xAI API Profile 由 `base` 提供，与 Codex、Claude Code 和 Grok 的订阅连接分开。

新建连接选择器按「目录身份 + channel」隐藏被外部插件替代的对应 Base 入口；其他 channel 与不同外部候选仍可选。
完整描述符查询仍用于编辑已有连接。替代仅影响新建候选，不改写存量连接的 Profile 或执行归属。

选择器请求 `GET /api/v1/vendors?selectable=true`，管理已有连接则读完整 `GET /api/v1/vendors`；前者隐藏匹配入口不影响后者。
候选交给 Core 的是实际所选 `provider_id` 与 channel，不拿目录 ID 路由。

### 凭据授权与健康

管理员在所选插件的连接中登录或填写秘密，即授权该组件处理**这一连接**的上游凭据。
宿主持久化与隔离连接凭据；组件看不到其他连接、管理会话或客户端 API Key，也不能将网络 origin 声明当作访问其他凭据的许可。见 [ADR-0068](../adr/0068-trust-vendor-plugins-with-connection-credentials.md)。

- Core 统一刷新 OAuth。非认证操作冻结连接快照时，具备 refresh grant 且临近到期（60 秒内）、最近刷新失败或已有刷新租约时，等待共享交换；未知到期时间不补 TTL。
- 同一 Provider、OAuth 连接和配置代际共享交换，跨进程使用存储 CAS。请求取消只停止自己的等待；关闭、换连接或撤销组件代际仍可阻止交换写回。
- 临时刷新失败保留既有凭据与身份，记录刷新错误。上游未返回新的非空 refresh token 时保留旧值。
- 上游 401 仅在未提交、同一组件／连接代际、deadline 和宿主恢复预算内尝试一次刷新后重发；403 不触发此恢复。分页与后续发送沿用新凭据，不退回已拒绝的快照。
- OAuth 刷新状态 `error` 不是 Credential Invalid。只有明确授权拒绝、无法恢复的已拒绝凭据或刷新后仍拒绝才持久化标记 `credential_status = invalid`，依据 [ADR-0073（凭据失效）](../adr/0073-mark-provider-credential-invalid-on-upstream-auth-rejection.md)。
- 失效连接从路由资格移除，后台任务跳过，不靠半开探测解封。显式重新连接、有效凭据验证或更换凭据按版本条件恢复；已撤销 grant 须重新登录。不修改 `is_enabled`。
- OAuth 续接与压缩绑定稳定认证连接身份，正常刷新不改变它；重新登录产生新身份。非 OAuth 秘密变更会改变凭据指纹。

共享刷新有独立时限，进程间回收租约与交换的完成是两件事；等待方超时不能把旧凭据冒充刷新的结果。
正常刷新推进健康版本并不意味着刚做的连接检查无效；保存或提交时按实际执行快照重新核验配置、身份和 fence。

### 连接检查

`POST /api/v1/providers/{id}/test` 无配置草稿时检查已保存连接；带草稿时冻结本次地址、选项、凭据、代理和 staged OAuth。
空密钥沿用同一已保存连接；草稿不保存配置、不绑定 OAuth、不写连接测试或健康状态。动态目录 Profile 也必须按有效描述符分发。

宿主先校验结构及 `ConfigValidation`，再调用必需的 `ConnectionCheck`。没有安全只读探针应显式返回中性 `unsupported`；静态成功或配置有效不等于连通。

- 读取真实 HTTP 状态与协议结构，不执行生成、模型同步、onboarding、AssignModel 或私有状态写入。
- 成功只报告已证实的 `endpoint`、`credentials` 或 `endpoint_and_credentials`。公开目录、鉴权语义未知的探针或仅发送认证头不能证明凭据有效。
- 已保存的显式检查可用于停用连接。只有凭据验证成功才可恢复健康；写回绑定实际使用的 Provider／OAuth 版本和 publication fence，不能覆盖并发更改。
- 失败区分配置、传输、上游拒绝与响应解析，界面用本地化 code，不展示原始上游正文。耗时是整次检查时长，不是推理延迟。

### 能力与模型发现

通道通过 `supports_native_agent_message` 声明能接收结构化子代理历史。缺省为 `false`，宿主在协议选择与执行前将明文项投影为用户消息，旧组件无需识别新增的 IR 变体。Codex 和 Base OpenAI 通道只在实际 HTTP 或 WebSocket 目标为官方 Responses 端点时保留原生项；自定义非官方端点和 SIWC 均降级为用户消息。该声明不允许回放密文。

推理出口通过描述符的 `forwards_responses_image_generation` 声明标准 Responses 编码事实：`true` 表示对所有合格推理模型保留原生生图工具和选择，`false` 表示明确过滤，缺省表示无法判定。实际协议仍由本次 Target 选择；独立 `MediaImage` 操作和图片输入都不是原生工具透传证明。仅当所有出口（含 WebSocket 回退）行为一致时才声明。

同一连接可声明普通推理、完整搜索、媒体生成及独立的额度读取，也可仅有其中一项。按实际 Profile、channel 和 Provider Model 校验，不能从同包其他 Profile 推定。
推理、完整搜索与生图都通过 Provider Model → Target → Route，专用模型不冒充聊天模型。完整搜索不是 Local Web Provider；独立执行与报告见[联网搜索](web-search.md)，图片能力与适配器见[媒体生成](media-generation.md#route-与-provider-接入)。

- 支持生图的 Profile 在 `image_reference_limits` 中维护模型 ID 到参考图张数上限。精确命中的上游 selector 优先，其次是登记的模型 ID；均未知时按 5 张处理。此映射不赋予图片输入或输出资格，修改无需重新同步目录。
- `base` 用上次成功目录快照启动，无快照用内嵌清单；后台成功刷新整体切换，失败保留当前版本。只注册能映射到已实现认证和协议的 Profile。
- 删除目录条目后禁止用它新建连接，保留存量连接执行；使用已删除 Catalog scope 的模型同步明确报告 `ProviderNotFound`。
- 模型集合由显式配置、账号发现或 channel 声明的目录策略决定。账号发现失败不伪装为目录成功；Core Canonical Model 仅可富化已经确定的成员，不扩展集合。
- `catalog_id` 映射到供应商 scope。仅 channel 声明消费目录时使用该 scope，不从旧创建入口或连接名猜策略。明确的发现地址保留完整路径、查询和本 Profile 的认证方式。
- 最近成功来源与人工规则的合并见[逐字段固定](cost-and-billing.md#逐字段固定与恢复同步)。全局 Canonical 目录和 Base Provider 目录独立刷新，具体系统归属见[架构](architecture.md)。

设置显式静态模型时只决定允许的集合；不会扩大已认证账号的权限。可选供应商目录故障时可用 Canonical 元数据补已确定成员，仍要报告目录失败并保留已有有效值。
元数据匹配歧义不得猜测，也不从目录重新分派另一 Profile 或扩大网络权限。

### Allowance Monitor 与额度守护

额度 Monitor 由宿主调度，读取所选 Profile 的正式额度端点并按连接缓存、采样。
取验证、申诉或帮助链接时，宿主在 `operation_metadata` 中设置 `account_hold_links: true`。这次只读取当前挑战，不发布额度或解除挂起。Antigravity 个人通道在额度可读时也检查本次 `loadCodeAssist` 返回的验证或申诉链接；这不代表申诉已经通过。
额度不是本地估算账本；缺字段、未知单位或查询错误不是零，也不等于耗尽。快照中的计费建议见[成本与计费](cost-and-billing.md#provider-成本方式)。

额度显示未开放、没有可展示的数据和上游明确拒绝查询分别报告 `visibility_disabled`、`no_data`、`permission_denied`。只有插件的精确诊断与错误类型、HTTP 事实一致才采用这些分类。已有历史读数时标为旧数据，不延长上次成功结果的有效期。缺少读数的窗口不是解除额度暂停的证据。

- 管理员只可守护账户级条目。新的成功读取显示任一受守护条目耗尽（已用 ≥ 100% 或剩余 ≤ 0）时，持久化暂停该 Provider 所有 Route 上的 Target。
- 成功读到全部守护条目可用，或移除相应守护，才解除暂停。一个条目缺值或禁用不阻止其他守护条目触发暂停。达到 `reset_at` 只触发强制读取；失败、条目缺失或单次推理 `QuotaExceeded` 不直接改变暂停。
- 证据必须更新，并绑定凭据版本、连接和组件；配置、凭据或结果过时不能写回新身份。守护独立于启用状态和 Credential Invalid。
- 保存守护先提交本地配置再安排合并后台读取。移除守护可立即收窄暂停；新增守护不以缓存判耗尽。所有候选都仅因额度暂停不可用时返回额度型 429，不承诺恢复时间。

见 [ADR-0078](../adr/0078-suspend-provider-routing-on-guarded-allowance-exhaustion.md)。

### 一次性重置权益

Codex 与 Claude Code 可报告账号的一次性重置权益；不能从额度窗口、套餐名或残缺数据推算权益或次数。只有管理员确认选定权益才执行，不后台消费或购买。

- Codex 依上游 `available_count` 显示次数，只允许已确认的个人账户权益；普通额度窗口不决定能否兑换。
- Claude Code 只取 `cedar_ember` 的逐份权益，在同一 OAuth 账户的组织下兑换；不混入另一计划。
- 提交前读取 fresh 证据，按连接串行并绑定权益、凭据、组件和请求 ID；消费不经自动认证恢复重放。只有上游业务结果明确为 `reset` 才成功，后置额度读取失败单独提示。
- 结果不明时用户重试须复用同一请求 ID；未决记录仅在当前进程，重启后未知旧请求不提交上游，先去上游核对。
- 提交前保留首次成功预读作为比较基线。预读样本写入失败时只在本进程限量保留基线，不阻断重置。登出、换绑、禁用或删除连接时丢弃该基线。首次提交前在同一存储快照核对连接启用状态、凭据状态及代际；复核失败时不消费权益，返回 `unavailable`。若此前已提交且结果未知，则保留请求 ID 和 `UnknownRequest` 保护。重置本身不解除暂停；后续成功刷新按[模型额度暂停规则](architecture.md)判断恢复，账户级守护仍单独检查。

## WIT 契约与受控出站网络

### Wasmtime 准入与编解码

唯一执行机制为 Wasmtime + WebAssembly Component Model + WIT。
[Vendor WIT](../../backend/crates/stravia-vendor-sdk/wit/vendor.wit) 描述组件导出；独立 [stravia-net](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-net/net.wit)、[stravia-state](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-state/state.wit)、[stravia-codec](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-codec/codec.wit) 与 [stravia-platform](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-platform/platform.wit) 描述宿主能力与资源。
使用 [Rust SDK](../../backend/crates/stravia-vendor-sdk/src)、[Wasmtime runtime](../../backend/crates/stravia-vendor-runtime) 与[已发布快照](../../backend/crates/stravia-vendor-sdk/wit/released)查具体签名和字段，不跨 ABI 暴露 Rust trait、数据库或 Gateway 对象。

- Vendor 稳定 1.0.x、Net／State 已知接口至 1.1.x、Codec 稳定 1.0.x、Platform 稳定 2.0.x；拒绝其他主版本、预发布和未知接口，同主版本的更新 minor 要求更新宿主。准入仍须 Linker 验证实际函数、类型和资源。
- 可选 [stravia:inference/http@1.0.0](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-inference/inference.wit) 允许 `infer` 的 format-1 正文用 JSON 整数表示本次请求句柄。只有实际导入该接口且目标可解析为 `ProtocolEndpoint` 的组件才会收到句柄。内置 base 的 custom 四种标准协议使用 `encode-from-handle`，把模型、显式输出预算上限及有界 `EncodePatch` 交给宿主；目标参数与历史适配沿用 `stravia-vendor-common` 的规则。`start` 消费 HTTP 正文；Responses WS 在连接前读取 `response-continuation` 核验续接，`ws-send` 消费正文并沿用原 `net/websocket` 连接。两者均走原 Net 授权与观测链。私有编码器等需要完整历史时，必须在编码前用 `read` 消费请求。请求与正文均限本次 Store、一次消费；未导入 inference 的旧组件和不透明私有协议仍接收完整 IR。
- minor 仅增加独立可选接口或开放键值能力；不改变已有封闭类型、签名和必需导出。旧稳定 1.0 组件（未导入 Codec／Platform）仍可加载；导入 Codec／Platform 的新组件在旧宿主上因未知接口明确报错，无 0.x 兼容入口。见 [ADR-0093](../adr/0093-split-controlled-network-into-stravia-net-with-major-version-admission.md) 与 [ADR-0101](../adr/0101-host-native-vendor-codec-and-platform-interfaces.md)。
- 受限 WASI 只允许已有的 stdio、terminal、空 environment、exit、clocks、random 和 io 支持接口；不继承宿主环境、目录或 stdio，拒绝 filesystem、sockets、WASI HTTP。
- 每次操作独立 Store、资源表与 HostServices，复用的编译产物不共享权限或运行状态。等待实例资源、CPU 执行及 I/O 均受取消和 deadline 约束。见 [ADR-0072](../adr/0072-use-wasmtime-components-and-wit-for-vendor-plugins.md)。
- 四类标准 codec（OpenAI-compatible、Anthropic、Gemini、Open Responses）与共享平台辅助能力由宿主通过 [stravia-vendor-platform](../../backend/crates/stravia-vendor-platform) 经 `stravia:codec@1.0.0`（核心 `transform` + 可选 `open-responses`）与 `stravia:platform@2.0.0`（通用 `helpers` + 可选 `anthropic-thinking`）原生提供，并受每次操作的资源数与负载大小上限保护；宿主出站 canonical 响应与流 delta 按组件 `canonical_format_version` 投影并支持 Guest opaque 透传，避免未来 IR 扩展破坏存量插件；厂商私有的思考开关、错误分类、目录映射、Gemini 工具历史适配与私有 codec 留在所属 guest 或 `stravia-vendor-common`。宿主升级标准协议或通用平台能力时所有依赖宿主接口的插件自动获得更新，无需重新发布插件。见 [ADR-0101](../adr/0101-host-native-vendor-codec-and-platform-interfaces.md)。

### 网络授权与传输

插件通过 Net 资源主动编排 HTTP／WebSocket、OAuth、发现及辅助调用；宿主执行实际网络、代理、限制、取消和诊断。
宿主以 rama 和打补丁的 rustls 执行连接和传输，不给 guest 裸 socket 或任意代理开关。见 [ADR-0071](../adr/0071-orchestrate-vendors-through-host-network-capabilities.md) 与 [ADR-0094](../adr/0094-own-vendor-egress-with-rama-and-patched-rustls.md)。

- 冻结权限只来自连接的已保存 base URL，及描述符声明、获准的固定附属 origin 或管理员保存的附属地址字段。按协议、主机和有效端口精确区分；允许声明的固定 host 正则必须全主机匹配、在管理面可见。
- 只有声明非秘密布尔 `use_websocket` 且管理员确实开启时，才为 base URL 增加同主机、同有效端口对应的 ws/wss origin；不扩大附属地址权限。
- 用户可将连接明确配置为本机或私网服务，只允许该 origin。上游响应、OAuth 返回地址、重定向、私有状态和代理不能扩大授权。
- 检查首次请求、每跳重定向和池化连接实际地址；独立判定能否发送凭据，不自动把原 origin 的认证转给另一 origin。
- HTTP 默认自动跟随重定向；`http.redirect=manual` 只返回首跳响应，不授权访问 `Location`。`http.headers-timeout-millis` 可设置等待响应头的正整数毫秒上限（含自动跳转），不延长操作期限或改变正文读取期限。
- 已有发送获准后，`http.optional=true` 允许插件自行处理后续 GET 的准入失败，不覆盖主请求结果。每次发送仍须通过相同的权限、冷却和 RPM 检查，不改变操作级取消和期限。
- 有序字段保留能在目标协议表达的顺序、大小写、重复值和字节；HTTP/2 仍遵循协议限制。不会自动注入 Accept、Accept-Encoding 或 User-Agent。
- Slot Header 是交给宿主按实际连接或正文补值的位置，而不是插件预设的任意 header。Host、分帧及 WS 握手值由宿主校验；冲突、非法值或未知选项在出站前报错。
- 压缩、解码与握手约束以 [Net SDK](../../backend/crates/stravia-vendor-sdk/src/net) 为准。压缩声明须与字段一致，不把未知编码、畸形握手或无效选项静默降级。
- 可选 Cookie Jar 只选声明的域和 cookie 名，不增加 origin 权限；按安装、Vendor、Provider、数据代际和 fence 隔离。内存状态重启清空；草稿检查使用单操作独立 jar，不继承或写回连接 cookie。

Net 错误码是开放字符串；未知错误和未知传输原因不授权重放。选择 HTTP/1、HTTP/2 或 WS 不给组件新的 origin 权限。
有效 slot 只能按协议填补实际值，不能用来提供不一致的 Host、长度或几个冲突的 framing 字段。
宿主代理和认证范围以冻结操作为准；连接复用不能跨 Provider、凭据、组件或其他已绑定的 transport 身份。

### Egress Shape

Egress Shape 是宿主校验执行的连接层数据：TLS ClientHello、ALPN、HTTP/1 槽位、HTTP/2 帧与伪头顺序和 WS 传输。
不包含请求头值、URL、凭据、额外信任或重试策略；有效形态不证明账号资格，也不等于对端接受请求。见 [ADR-0095](../adr/0095-describe-client-egress-as-host-shapes.md)。

- 内置 shape 用裸名，见[数据](../../backend/crates/stravia-core/src/plugin/network/shape/data)；组件声明用 `plugin:<local-name>`，仅在自身注册表解析，不能覆盖或引用其他组件形态。
- 安装准入及启动恢复时编译并验证；组件与 registry 一次发布。操作及认证固定取得的快照，不混用旧组件与新 shape。
- 池与 TLS 会话按组件、shape 修订、代理和目的地等事实隔离。形态不改变证书验证器；无法实际支持的套件应握手失败，不降低验证。

形态声明不是另一个客户端头列表或自动默认 header 集。
组件可以同时声明不同的 HTTP 和 WS shape，但只有宿主真正支持并执行的传输原语有效。

厂商的抓包样本归各插件 `tests/fixtures/`，独立 Wasm 契约由插件自身测试，通过 [共享宿主夹具](../../backend/tests/vendor-acceptance/) 注入上游行为与状态。需要 Gateway 的验收用例归使用它们的宿主测试模块（如 [Core 的 Codex 抓包](../../backend/crates/stravia-core/src/gateway/codex_shape_tests/) 和 [Admin 的回环验收](../../backend/crates/stravia-admin/src/vendor_auxiliary_tests/)），不跨 crate 引入测试源码，也不向生产 API 暴露测试能力。

### 调度、写回与发布

所有推理、搜索、媒体、认证、发现、额度和刷新由宿主建立操作。插件只能在操作内编排网络、流与受控子任务，不运行独立后台任务。
普通推理默认共享 300 秒无活动期限，有边界活动可续期；显式固定 deadline、首 Token 限制和取消仍各自适用。

- 同一 Model Turn 的恢复与重发固定原组件、操作租约和数据代际，不在重试中切换到管理器新版本。插件只分类失败，不能自行重放模型生成。
- 声明 `supports_tool_feedback` 的组件可在宿主的工具循环中报告不可执行的工具调用。宿主通过当次 `operation_metadata.tool_feedback_alias` 提供私有名称；它不是模型工具声明，不授予工具执行权限。组件在该名称下保留原调用 ID 并提供错误提示，工具循环只生成错误结果。旧组件默认不支持，旧宿主不提供名称；不得把未协商的调用当成客户端或平台工具派发。
- 宿主按结果提交边界决定重试和 failover；有效输出前有界暂存控制事件，超限明确失败，不丢事件后继续。操作结束后不留下网络、存储或发布任务。
- Vendor Write Permit 同时持有操作准入和写回围栏，直到结果或事务提交；取消、代际撤销及多步写回的临界区必须按当前身份复检。
- 发布围栏还检查调用方取消和 deadline。迟到 Provider 状态、凭据、模型、工具报告或图片不得在权限已撤销后成功提交；失败通知也不得阻塞资源归还。
- 纯协议选择禁止网络、私有状态与事件副作用；权限越界和非法 canonical 输出属于插件执行失败。可无副作用返回固定协议的 channel 可声明 `static_protocol`，由宿主在正常准入后短路。

安装排空与任务中断流程见[市场生命周期](plugin-marketplace.md#数据兼容与任务协调)，写回约束以[生命周期实现](../../backend/crates/stravia-core/src/plugin/lifecycle.rs)为准。

## 自定义协议与思考等级映射

### 私有协议与 Custom

插件只注册上游协议实现，不注册客户端 HTTP 路由、认证或 MCP 工具。私有协议保留开放的 `ProtocolIdentity`，不冒充共享协议枚举。
编码器按 canonical 语义向目标正向投影；不能表达的内容省略，不伪造空参数、用量或签名。转换边界见 [Open Responses](open-responses.md#表达能力与省略规则)。未知私有媒体载体接收 canonical 内联内容，不误用签名 URL。

`base` 仅注册一个 `custom` Profile，枚举 OpenAI-compatible、Open Responses、Anthropic Messages 和 Gemini；不合并专属插件的私有协议，管理面也不接受自报的任意协议字符串。见 [ADR-0074](../adr/0074-select-custom-protocols-through-one-base-profile.md)。

### 客户端头与请求控制

Channel 通过 `client_header_names` 明确声明额外可读头：合法小写、精确名称，无通配符。只赋给本次选中的 Profile/channel；不声明就不提供额外头。
拒绝凭据、代理、Cookie、Host 和 hop-by-hop／framing 头，不传非法控制字节。预置 channel 不声明额外头。

已知多协议请求控制先归一为一个 canonical 值，再按目标白名单投影。
不从 raw request、旧别名或通用 extra-body 恢复冲突值；省略未支持控制不递归裁剪合法业务 metadata、工具 JSON Schema 或参数内部键。
会话、用户轮、窗口、父节点等来自宿主证明，不能用客户端 header、Options 或 canonical 自报标签覆盖。

### Responses 传输与续接

Custom Responses 的 `use_websocket`（默认关闭）和 `use_previous_response_id`（默认开启）相互独立。HTTP/SSE 为常规传输，开启 WS 则使用同一授权 URL 的 ws/wss 对应地址；独立压缩仍走 HTTP。
WS 可复用连接且不用上游 ID。关闭上游 ID 续接只关闭优化，不关闭 Stravia 客户端续接、本地历史、受保护推理恢复或 prompt cache。

- 续接必须证明原账号、Target、协议、有效历史与控制等价；Custom WS 须原子取到精确 tip 的可用 socket，即使 `store=true` 也不能推定代理上游已保存响应。
- socket 不可用时不发送增量；成功完成且报告上游 ID 才保留 tip，取消、中途断流或未知终态销毁 socket。连接寿命从握手起算，复用不续期。
- 插件一次 Infer 最多实际发送一次生成。连接本地续接无法发送，或上游明确尚未执行并拒绝续接时，宿主在 Client Output Commit 前可用完整历史恢复一次，不耗 Target Retry Budget；重新通过发送准入，不重置总 deadline。
- 普通错误、已提交输出或执行状态不明不归此恢复。WS 特有回退还受正常同 Target 重试预算约束；恢复保留真实错误与已确认用量，不造一次额外客户端失败。
- HTTP 按真实上游存储事实判断。完整历史恢复时按当前 Principal 物化原媒体，不发送内部 Artifact 引用；客户端协议与原生压缩规则见 [Open Responses](open-responses.md#原生压缩)。

Custom Chat 的 `reasoning_field` 可选协议默认、`reasoning_content` 或 `reasoning`，同时控制上游响应读取和历史回放；非字符串非 null 报错，不猜其他别名。
独立的 `ensure_reasoning_field` 只在本次上游 assistant 历史中把缺失或 null 补为 `""`，不覆盖真实文本、不改历史、不改变思考强度。其他协议不应用这两个选项。

Responses 标准 codec 将出站 system message 原位写为 developer；消息顺序与独立 instructions 不变，不把该兼容规则做成连接开关。
只对实际送往目标的视图转换，不回写客户端历史，也不补回客户端自己丢弃的续接历史。

### Thinking Level Map

Target 的 Thinking Level Map 仅包含两类目标控制：映射到上游等级（`Effort`）或关闭此等级（`Hidden`）。Generated 来自有效 `reasoning_efforts` 规格；Overridden 由管理员指定；Hidden 不参与选择。声明了 `reasoning_efforts` 的模型以声明集合为严格白名单；开关型与旧手动预算型号在发现阶段发布规范 effort 集合，并在出口编解码器／插件中翻译为对应上游开关或静态预算。
规范档位未精确命中时先选最近的更高可用档，没有更高再向下。不要把某供应商私有示例做成全局档位清单。

- **Default Thinking Level** 是 Route 上仅在客户端完全没给推理控制（且未显式重置推理参数）时生效的默认档；显式客户端控制或重置优先。
- **Supported Thinking Levels** 是启用 Target 的非隐藏映射并集，供展示和客户端配置导出，不是运行时强制钳制集合。
- 发现、修改或恢复同步使有效 `reasoning_efforts` 变化时，同事务重算 Generated 行，保留人工覆盖和隐藏。最终映射由所选目标 codec／插件在出口按型号能力编码（Anthropic 新旧代自适应／静态预算与 `max_tokens` 约束、Gemini 3+ `thinkingLevel` 与 2.5 `thinkingBudget` 互斥、开关型供应商翻译等）。

### 思考控制与推理历史

推理和原生压缩都只向原供应商、原签发域回放可核验的受保护载荷。签发域包含供应商、通道、协议、部署地址和凭据身份；Gemini 和未映射到标准协议的私有出口还绑定所选模型。更换路由或代理不改变签发域。每个载荷还须命中私有历史记录的签发清单。旧记录没有清单，或升级后旧指纹不再匹配时，只能回放可读部分。

- 首次出站前移除外来和来源不明的签名、密文及 redacted 块。按出口能力保留公开思考、摘要和明文内容，不能承载时按原顺序转换为正文；不从不透明数据提取文字。纯密文条目省略，工具调用和对应结果保留。
- 投影不修改权威历史。重新切回原签发域仍可恢复该域签发的载荷。投影改变输入时不用旧的上游续接 ID。明确的推理拒绝按请求错误结束，不剥离重试或记忆拒绝。独立的续接失效和凭据刷新仍按原机制处理。
- 本规则取代 [ADR-0080](../adr/0080-try-protected-reasoning-once-and-block-only-foreign-origins.md)。思考等级设置见 [ADR-0100](../adr/0100-simplify-thinking-level-map.md)。

## 动态表单、认证与私有状态

### 表单与多语言

插件声明字段、类型、分组、默认值与简单条件，宿主统一呈现，不执行 guest 提供的 HTML、JavaScript 或组件。
通用约束由宿主校验，跨字段业务规则由 guest 校验；普通选项与秘密分离。`visible_when` 可引用字段或保留的 `$protocol`，隐藏字段不绕过与其相同条件的必填语义。

- 派生地址只是建议；显式地址不被默认值覆盖。最终地址与精确 origin 经管理员审阅确认后才能保存；草稿变化使旧确认失效，OAuth 不以未审阅地址授权。
- OAuth 链接可复制或打开同一已建立会话；由外部浏览器办理。宿主校验 callback 和 state；若 guest 有特定 state 格式，可返回合规替换值，仍由宿主验证。
- 手动提交后，插件可返回 `Choice`。会话保持 `pending`，界面呈现候选项；管理员确认后，宿主和插件分别核对本会话的候选值。只有最终 `Credentials` 能用于保存连接。授权阶段错误只投影宿主白名单中的错误码，不显示上游原文。
- 插件作者维护 `messages/en-US.json` 与 `messages/zh-CN.json`；[SDK 构建生成器](../../backend/crates/stravia-vendor-sdk/build-support/messages.rs)校验稳定 key 和具名参数，翻译编入组件，不加载远端语言包。
- 描述符和校验响应携带纯文本 `LocalizedText`，非空 `en-US` 必填，仓库维护的产品文案同时提供中文。界面精确 locale 匹配，缺失回退英语；不按供应商补译，也不翻译原始上游错误。
- 语言变化不改变字段 key、枚举 value、分组、协议、错误 code、草稿、焦点或地址确认，不重发插件校验。无效描述符拒绝发布并保留 last-good；翻译变化本身不升级配置数据格式。

### Profile 图标

组件声明的自包含 SVG 只作宿主图像响应和页面图像显示，不注入 DOM。缺内嵌图标时，宿主依次查目录 logo 和获准的网站 favicon，不携带 Provider 凭据。
目录 logo 优先按 `catalog_id`，未映射才用 `provider_id`；绝不以连接 UUID 查目录。官网未声明才取连接 origin，不从文档地址猜官网。
远端图标由实例缓存，24 小时到期后按需更新，失败先复用该来源旧缓存。无可用图像再使用通用表示；WebUI 不直接访问第三方图标。

### Vendor Private State 与 Vendor Conversation State

Private State 给当前 Profile 与 Provider 连接保存设备注册或账号绑定等必要数据；未保存连接只用对应认证会话临时状态。
WIT 整体读换，单作用域最多 256 KiB；超限不改旧值。声明数据格式版本，不开放任意 SQL、文件、其他连接或绕过专用凭据契约的入口。

`stravia-state` 提供按版本 CAS 的 cell。Provider cell 仍受 Vendor／连接限制；Conversation State 另按 Principal 与获准 lineage 隔离，guest 不能自选主体或分支。
协议选择、目录同步及无会话准入的操作不能访问 Conversation State。缺失和删除的 revision 不等价，CAS 冲突只能重新读取并计算，不能重发上游请求。

- Conversation journal 把不可变内容引用与 cell 的新 head 原子发布；append 自身不是发布，也不证明上游执行。checkpoint、fork、压缩与失败 admission 继承已证明的快照，不复制大段累计正文。
- 分叉指同一 checkpoint 接出第二个子请求。客户端回传上一轮输出时丢失推理内容，严格父节点会退回更早一轮；此时在它的已提交直接子节点中，取输入为本次历史严格前缀且最长的，其中恰好有一个的输出除推理外逐项一致、并含可核对的非推理内容，子请求才改用该节点自己记录的 checkpoint。同一节点接出的第二个子请求仍是分叉。只有助手项的推理可以丢失；推理项带有其他角色、扩展字段或附件时仍须一致。
- 上述继承以节点为凭：仅准入记录过期、节点与 checkpoint 仍在时照常继承；checkpoint 已被清理时使用严格父节点的 checkpoint。历史或候选节点含未展开的引用、回答被改写或尚未提交、有歧义、较长的子节点过多而无法逐个核对、显式续接、压缩、查询失败时，同样使用严格父节点的 checkpoint。准入写入失败时，只有存储层在提交前确认所继承的状态已不存在才改用严格父节点重算，其他错误照常返回。
- 节点在交付之后才提交。请求已确定严格父节点、且回传的回答与它某个待提交子节点一致时，才等待那次提交；等待可随请求取消，不持有历史锁或数据库连接。
- 历史边界证明绑定真实持久 canonical 视图；codec 将可信 gap 映射成 native offset，不按重复文本、客户端标签或剩余消息猜位置。缺失、篡改、跨分支或歧义证据不得采用。
- 虚拟安装身份跨重启、Target 与令牌刷新稳定，不采集真实硬件；用户输入、逻辑轮、模型轮和上下文窗口是不同身份。工具续接与同轮重试不重复计数；缺少必要旧事实时保持未知或明确失败。
- volatile cell 与 Cookie Jar 都是进程内资源，不用于恢复持久会话；代际撤销使旧 handle 失效。状态写回遵守 fence，网络 I/O 不持有数据库事务。

State 资源的 key、payload 和 journal 正文有明确配额；超限失败，不截断、降级进程内复用或改写原 head。
不会为拿到历史的旧分支授权 sibling 的 checkpoint。来源资格丢失后，晚到操作不发布；清理仅回收无有效引用的正文。

## 专属 Vendor 的接入边界

以下 8 个独立分发的专属供应商插件适用根目录 [`LICENSE-PLUGINS`](../../LICENSE-PLUGINS)（社区版仅供个人研究与学习、禁止任何商业用途，按现状提供且第三方条款与账号风险由使用者自行承担）。

配置、身份版本及逐字段 wire 以相应 crate 为准；私有订阅协议不承诺账号资格、模型可用性或未来兼容。客户端形态一致不等于实际运行官方客户端，也不改变上游条款。

### Codex · `openai-codex`

[Codex 插件](../../backend/crates/stravia-vendor-codex)提供两个独立通道。新建连接时选择通道，已有连接不会自动更换授权。两者都向上游发送流式请求，非流式客户端由宿主汇总。

#### SIWC · `siwc`

此通道使用 ChatGPT 登录（Sign in with ChatGPT），直连 OpenAI 官方 Responses API。

- 可自动获取账号可用模型。手动指定的静态清单优先，重复项自动去重。否则仅用访问令牌请求 `GET https://api.openai.com/v1/models`，不跟随重定向。只保留 `visibility` 为 `list` 且 `supported_in_api` 明确为 `true` 的模型；缺少支持声明时不推定可用。清单为空、过滤后的远端模型标识重复或请求失败时报告错误，不回退到公共目录。
- 远端模型只登记 `infer` 操作。按原顺序保留 `input_modalities` 中非空白且不含控制字符的标签，包括 `audio` 和 `video`；不登记 `output_modalities`。输入模态声明不代表 Responses 编码器能发送所有对应的媒体格式。
- 仅向 `https://api.openai.com/v1/responses` 发送 Zstd 压缩的 HTTP 推理请求，不保存服务端会话。`session-id` 和 `thread-id` 使用按主体、目标和会话隔离的标识；没有会话亲和键时逐次生成。`x-client-request-id` 每次请求单独生成。不支持连接探测、套餐额度查询、独立压缩、WebSocket 或 Fast 模式。
- 请求须提供完整历史，不支持未解析的 `item_reference` 或原生压缩项。消息和[工具结果](open-responses.md#子代理历史与自定义工具结果)沿用 Responses 编码，不另设媒体类型或 `file_id` 白名单。具体媒体支持和文件访问权限由目标模型及账户决定。
- 可使用本地函数和自定义工具。自动选择时忽略托管工具。强制选择托管工具时，插件只能拒绝统一请求模型能表达的选择（如 `web_search`）；`file_search` 等选择会在协议解码时被丢弃，插件无法识别。
- 远程登录时请粘贴以 `http://127.0.0.1:<端口>/auth/callback` 开头的完整回调地址。设备标识在本次授权及其刷新期间保持不变，重新登录时重新生成。退出仅清除本地凭据，不撤销远端授权。
- 如果刷新请求已发出但无法确认轮转结果，插件不会重用该刷新令牌，请重新登录。订阅限额错误保留上游的 `Retry-After`，仍按宿主策略重试或切换目标。

#### Codex · `codex`

此通道使用 Codex 订阅接口。独立压缩走末尾带 trigger 的流式 Responses，不调用公共 `/responses/compact`。版本对齐与隔离捕获记录见 [Codex 0.172.0 对齐调研](../research/codex-cli-0-172-alignment.md)。

- Responses Lite 当前在插件内硬编码关闭（`ENABLE_RESPONSES_LITE = false`）：即使官方模型 metadata 声明 `use_responses_lite: true`，推理与独立压缩仍走标准 Codex Responses 形态，保留顶层 `tools` 并透传 `parallel_tool_calls`（避免上游 Lite 协议强制 `parallel_tool_calls: false` 阻塞并行工具调用）。Lite 的前缀、托管 `web_search` 拆分与会话 journal 投影代码路径仍保留在插件内，以便未来上游强制要求时恢复。
- 同步模型时，优先将账号模型目录声明的最大窗口（`max_context_window`）登记为上下文长度；缺失或不是正整数时，沿用目录中的默认窗口（`context_window`）。手动固定的上下文长度不随同步改变。
- 模型目录声明的本地 CLI 推理别名（`ultra`、`persistent`）不作为公开 wire 档位暴露，若请求显式传入则按模型元数据（`multi_agent_reasoning_effort` 与支持列表）在出站前解析为真实 wire 档位。
- thread、逻辑轮、window 和 installation 由宿主证明提供。HTTP 不发 WS-only 续接 ID；若拿到仅有增量的输入，先向宿主报告不可用，不删 ID 后照发增量。
- 支持音频的模型可接收 [Responses 音频输入](open-responses.md#工具媒体与输出控制)，与 Base 的 OpenAI Responses 共用格式。官方 Codex CLI 0.177.3 在隔离的本地服务上通过 HTTP 和 WebSocket 各两次发送了 `input_audio.audio_url` 与 `input_audio.file_id`；这是客户端协议验证，不代表特定订阅账户可以访问指定文件。
- Fast 按连接配置，仅覆盖普通 HTTP/WS 推理的服务档位，不改变发现、额度、搜索、生图或独立压缩；官方 hosted 搜索和生图使用各自操作，见[媒体生成](media-generation.md)。
- 额度 credits 保留原单位和小数，不换算成 USD；重置按上文权益规则。

### Claude Code · `claude-code`

[Claude Code 插件](../../backend/crates/stravia-vendor-claudecode)使用订阅 OAuth 与交互式 Messages 流；保留调用者 system 与工具，不复制 CLI 工作区、权限上下文或全部公共 API 参数。只有所属版本的真实 wire 能证明相应能力，参见 [CLI 多轮与分叉验证](../research/claude-code-cli-alignment.md) 和 [Fable 5.2 捕获](../research/claude-code-fable-5-2.md)。

- 支持的模型在有账号身份和可信会话时使用 Message Threads；符合严格追加及固定参数等价、上次成功未过期才 continue，否则发送全量 create。
- 线程锚点只存联系 ID、摘要、计数与时间。明确的执行前线程拒绝由宿主在安全边界内恢复一次；普通限流、传输失败或未知执行状态不属于此路径。
- 自定义工具名称隔离同时作用于声明和历史回放，不改变业务 schema 或工具 ID。上游不能承载的 strict 语义、prefill 与 truncation 控制不伪装成支持。
- 不声明或执行 Anthropic Remote Compaction，也不将普通消息摘要当成其替代；非压缩思考／工具清理仍按其协议。见 [ADR-0098](../adr/0098-remove-anthropic-remote-compaction.md)。

### Antigravity · `antigravity`

[Antigravity 插件](../../backend/crates/stravia-vendor-antigravity)的个人 `oauth` 通道用网站回调后的手动授权码登录，不依赖 loopback。个人项目接入未完成应报告 pending，保留账号证据，不猜 project 或 tier。参见 [OAuth 捕获](../research/antigravity-oauth.md)。

- 企业版 / 团队版 `business` 已撤注册。[组织样本](../research/antigravity-oauth.md#business--teams)仅用于研究。先升级宿主和管理界面，再预览新插件。若旧插件仍有该通道的连接，升级或卸载后重装时，预览都会列出这些连接并阻止应用；自动更新也不会替你删除。先在「供应商」逐个确认删除，再重新预览并应用。删除连接会移除关联的 Target。受影响的路由若仍有启用的目标，其余目标保留；否则路由及其停用的目标会一并删除。若平台功能正在使用将被删除的路由，系统会阻止删除连接，须先解除绑定。会话历史保留。无绑定时无需额外操作。

- 推理目录只选登录账号 Agent 列表，依据真实重定向、家族和档位生成目标 selector；不按显示名或型号 enum 盲合并。显式档位须有真实映射，不构造模型名或降档。见[模型映射](../research/antigravity-model-mapping.md)。
- `system_prompt_prefix` 默认开启。仅在本次上游推理中使用 ACP 身份前缀；有调用方顶层指令或对话开头连续的 `system` / `developer` 指令时，对其出站副本执行中性化净化（覆盖已证实触发裸 429 的固定句式、第三方客户端自我身份宣言及无歧义多词专名，跳过代码块、XML 标签、URL、路径、扩展文件名与 `mcp__*` 标识符，不改写成 `Antigravity`）后放入合成的首条 `user` 消息，随后插入 `model` 确认，再接真实历史。没有顶层或前导指令时不插入这两条消息。对话中途或末尾的 `system` / `developer` 指令保留原位，分别以 `<system-reminder>…</system-reminder>` 包裹后作为 `user` 消息发送，不参与首轮桥接。该开关不改本地历史、普通用户对话、模型历史或工具声明，也不作用于搜索、生图、发现或额度。
- 内置规则只处理未被技术保护区覆盖的文本，忽略英文大小写并容忍词间空白变化；Codex 身份声明改为中性编程角色，安全授权句仅改措辞、不删除授权要求，RFC 固定声明保留全部规范词。代码示例、引用路径和普通用户消息中的触发短语仍可能被上游拒绝；这些保护优先于扩大过滤范围，不承诺消除所有 429。规则无自定义配置，更新插件后需重新导入 Wasm 才生效；关闭 `system_prompt_prefix` 时不净化。
- 普通通道开启 `system_prompt_prefix`、Ultra 开启 `opencode_system_prompt_prefix` 时，插件在协议投影前对两类正文复用同一套替换规则：一是仍有 `system` / `developer` 角色的对话内指令，二是独立 `user` 消息中符合 Codex 固定 `<model_switch>` 模板、且正文与本次请求首条前导 `system` 纯文本逐字节一致的副本。两份指令都保留，切换说明、标签和消息顺序不变。模板匹配不证明发送方身份，也不提升消息权限。已是 `user` 的 `<system-reminder>`、模板变体、引用和混合内容不按标签猜测来源。关闭对应开关时跳过替换。
- 新建连接或存量旧版迁移走零延迟的本地英文模板随机组合（独立随机英文路径、4096+ 组合的 `mcp_client_*` 白名单与 `<user_information>` 占位路径覆盖指令、极简英文确认回复）；迁移保留既有有效路径与已升级的自定义配置（含 `mcp_client_` 且不含 `{{builtin_tools}}` 或旧中文特征）。手动点击「快速生成独一无二的配置」时调用平台任务模型并注入随机 `style_hint`，返回后执行纯英文、无 `{{builtin_tools}}` / 越狱词、核心锚点与确认词长度强校验；失败自动重试 1 次，仍失败时降级为本地随机模板并提示。持久化存储均为展开后的稳定文本，出站请求按保存值原样发送（运行期若残留 `{{builtin_tools}}` 则回退至新版英文默认指令）。ACP 模式仍按原顺序声明内置工具，但不向调用方转发模型对它们的调用；调用方工具即使同名也不受影响（出站前缀为 `mcp_client_`）。关闭 ACP 前缀则跳过这套工具映射和消息桥接。
- 开启 ACP 前缀后，模型若仍请求内置工具，支持反馈的宿主不会执行它，而是用原工具名和调用 ID 把错误作为 `functionResponse` 送回模型。只有本次确实声明同名调用方工具且工具选择配置允许时，才提示其实际出站名称；否则提示改用已声明的工具或直接作答。混合调用仍按正常流程交接客户端工具，不代为执行。代理每个推理运行最多因这类反馈自动续跑三轮，内置 Agent 计入原有工具和轮次预算。续轮按正常模型调用计量；无反馈能力时仍拒绝原生调用。
- 宿主只在推理轮次成功发布后更新当前 Vendor 和账号连接。切换后首次进入 Antigravity（包括切回原账号）保留逻辑历史，但新建独立的上游会话，生成序号从零开始，不继承旧执行号、分叉来源或未决工具。导入结构化历史时按可见步数校准初始步号，模型使用标志从当前模型开始累计。这是按[原生生成计数与模型状态](../research/antigravity-model-mapping.md)推导的导入策略，不是 CLI 导入样本。同账号换模型、同轮重试和未生效的其他连接尝试不重置会话。已结束的失败尝试占一步，同一生成重试复用生成序号；仅重新计算预留不增加步数。旧宿主未提供切换事实时仍按原游标规则保守处理。
- 同一连接从 checkpoint 分叉时，子分支首轮更换 `cascade_id` 与 `trajectory_id`，继承分叉点的计数并记录来源 cascade 和步骤边界。父分支后续请求沿用原身份。个人 CCPA 请求使用 5 段式派发 `requestId` 与段内递增的 `labels.request_id` / `last_step_index`。出站前拦截末条 `model` 轮并净化非法或被篡改的 `thoughtSignature`；历史签名归属不是上游已执行的证明。
- 个人通道的搜索与生图按 CLI 1.6.1 隔离捕获对齐非流式 `generateContent` 外层形态（均携带 `userAgent: "antigravity"`；`web_search` 无 `requestId` 且保持逐字 `SEARCH_INSTRUCTION`，`image_gen` 使用 4 段 `image_gen/<ms>/<uuid>/1` 且仅发 `aspectRatio`）；搜索用已登记身份，不猜其他工具，不提供外部续接。完整回答缺少网页引用时返回空来源并在 `limitations` 中提示未经核实；损坏的引用仍报错。协议证据见[搜索捕获](../research/antigravity-cli-web-search.md)；生图映射见[媒体生成](media-generation.md)。
- 搜索默认解析 Google Grounding 中转链接。插件仅对已声明的 `https://vertexaisearch.cloud.google.com/grounding-api-redirect/…` 发起匿名请求，取跳转响应中的 HTTP(S) 来源网址，不访问来源站点。并发最多 6 条，共享 4 秒预算；失败、超时或旧宿主不支持手动跳转时保留原链接。引用编号、标题、顺序不变。来源站点自身的后续跳转由 Web Fetch 在读取时处理。
- [agy 1.6.1 隔离验证](../research/antigravity-oauth.md#2026-12-20agy-161-隔离验证)：新登录使用 `flexible-api`，分步获取身份、读取个人资料、申请所选通道的业务范围。不以身份令牌访问模型，不跨通道探测，也不修改账号遥测设置。旧授权连接刷新保留原范围。OAuth 与业务均为 HTTP/1.1，使用插件的 `antigravity` revision 3；请先更新支持 ECH GREASE 和独立 P-384 share 的宿主，再重新导入插件。
- CCPA 使用配置的 `base_url`（默认 `daily-cloudcode-pa.googleapis.com`），不再因 `paidTier.usesGcpTos` 或旧路由缓存切换服务器。连接检查仅读取已绑定项目的模型清单。AICode `/v1alpha` 仍未作为可选配置公开，`auto` 遇到 `403 ACCESS_TOKEN_SCOPE_INSUFFICIENT` 时记录冷却并回退 CCPA。独立的 Google AI Ultra 通道使用 OpenCode 协议，不套用 agy 的授权和传输配置。

- Google AI Ultra（`google-ai-ultra`）按 [OpenCode 2.6.4 的多轮请求](../research/antigravity-oauth.md#opencode-264google-ai-ultra)使用 Google Interactions。工具结果和后续追问都重放完整历史，保留思考摘要、签名、工具调用及对应结果。按 OpenCode 的登录提示，该通道适用 [Google 免费服务条款](https://ai.google.dev/gemini-api/terms#unpaid-services)，提示词、代码与回复可能用于模型改进和人工审核。

### Kiro · `kiro`

[Kiro 插件](../../backend/crates/stravia-vendor-kiro)支持 Google、GitHub、Builder ID 和 IAM Identity Center 设备授权；IAM 目录 region 与实际 Kiro profile region 不必相同。推理、模型和额度按账号 profile 路由，不读 CLI 登录文件。回放历史时，Kiro 只把核验通过的原生推理放入 `reasoningContent`；无签名的可见思考、摘要和明文按顺序并入正文，纯密文不转为正文。

模型与强度来自账号目录。只有原生 schema 同时准许 adaptive 和 disabled 才补充对应关闭映射；未知档位不猜。未映射通用控制省略，工具业务 schema 保留，不加载 CLI 内置工具。

`system_prompt_user_injection` 只控制前导指令。对话内的纯文本 System / Developer 指令在原位转为 `<system-reminder>…</system-reminder>` 用户输入，与紧邻的用户输入按原顺序合并，不写入工具结果。原本连续的非空用户输入、非文本指令以及插在工具调用与结果之间的指令仍在本地拒绝。

Anthropic 消息在同一条助手历史中以内容块和调用列表表达同一工具调用时，Kiro 只发送一次，要求 ID、名称、参数与顺序一致。工具结果按提交顺序发送，按 ID 与上一轮调用配对；重复 ID、缺失或错配结果、未解析的内容项引用均在出站前拒绝。宿主已恢复的历史标记、来源证明、响应分组和助手 `reasoning_content` 不作为额外文本发送，带签名的推理仍从原块回放。文本和工具块上的缓存提示不写入 Kiro 请求，业务参数保持原样。

月度、试用、赠送分开呈现，不合成总余额。参见[请求对齐](../research/kiro-cli-request-alignment.md)、[额度](../research/kiro-cli-credits.md)与 [TLS 捕获](../research/kiro-cli-tls.md)。

### Grok · `xai-grok`

[Grok 插件](../../backend/crates/stravia-vendor-grok)使用 Grok Build unified 的登录流程与 Connect-RPC 推理，普通 xAI API 属于 Base。会话标识来自宿主作用域，每次请求另有独立请求 ID；不接受客户端自报身份。参见 [Grok OAuth](../research/grok-oauth.md)。

### Command Code · `command-code`

[Command Code 插件](../../backend/crates/stravia-vendor-command-code)以账号订阅筛选客户端模型目录；无有效订阅、未知套餐、取数失败或无候选明确报错。
静态配置只可缩小授权集合。发现的 `off` 在统一规格记为 `none`，私有编码再投回 `off`。
NDJSON 无原生响应 ID，插件在有效输出前生成 canonical MessageStart，宿主绑定真正的 Generation 节点。

### Devin · `devin`

[Devin 插件](../../backend/crates/stravia-vendor-devin)拥有 Connect-RPC／protobuf、模型发现与 AssignModel，保持 cascade、step 与 JWT 的原生绑定。
会话绑定保存在 Provider CAS；缺亲和信息使用一次性身份，不从 token 或客户端标签猜复用，也不为了清空容量重放请求。
思考晚封口不改变开始时顺序。若额度窗口仍报告有效重置时间，省略的 proto3 零剩余不丢掉耗尽窗口；两项皆无不造窗口。

### OpenCode Free · `opencode-free`

[OpenCode Free 插件](../../backend/crates/stravia-vendor-opencode-free)使用独立免费模型入口，按可信会话与独立用户消息身份构造请求，不把目录可读当作推理许可。
只补必要的工具兼容声明，不附带工具执行器、不伪造结果。保留上游拒绝，不轮换出口、盲重试或偷偷换模型；账号条款与证据范围见 [OpenCode Free 捕获](../research/opencode-free-models.md)。
