# Kiro CLI 请求对齐调研

## 2026-12-26：3.14.0 模式切换、工具及检查点

[stable 清单](https://prod.download.cli.kiro.dev/stable/latest/manifest.json)指向 [3.14.0（12 月 22 日发布）](https://kiro.dev/changelog/cli/3-14/)。[Linux x86_64 GNU 包](https://prod.download.cli.kiro.dev/stable/3.14.0/kirocli-x86_64-linux.tar.gz)的 SHA-256 为 `bd4b2664823f832994701aca7658d58ba6fd438c35f1146b6e34f5feed424852`，与清单相符。用 `install.sh --no-modify-path` 安装，`kiro-cli --version` 确认版本。另用下节相同摘要的 3.13.0 包作对照。两版 CLI 均在独立 Linux 命名空间运行，只开启 loopback，隔离 HOME、XDG、工作区和测试 CA。登录、目录、额度、AWS EventStream 都由不转发的 HTTPS mock 响应，未验证生产服务或真实账号。

### 启动与主请求

两版各两次 V3 TUI 启动，使用同一合成目录。3.14.0 的 `x-amzn-kiro-mode-identifier` 和顶层 `agentMode` 从 `vibe` 同步变为 `default-v2`，`conversationState.agentTaskType` 仍为 `vibe`。CLI/KAS 从 `3.13.0/0.66.179` 升到 `3.14.0/0.66.182`，Node 仍是 `22.23.4`。两版都报告 `os/linux#6.18.70`，这是本机内核标签，不是版本差异。插件按[本次直连样本](../../backend/crates/stravia-vendor-kiro/kiro-cli-http-contract.json)更新双 UA 和模式。TUI 默认工具清单缩短并出现 `tool_call`；插件仍只投影调用者声明的工具，不补发 CLI 内置工具。

- `ListAvailableModels`、`GetUsageLimits`、`GenerateAssistantResponse` 均为 HTTP/1.1 `POST /`、AWS JSON 1.0，显式 `content-length`，无 chunked。两版头序及尝试次数一致；目录和推理 `max=3`，额度 `max=1`。KAS 目录、额度均带 `origin`、`profileArn`；原生登录阶段额度还带 `isEmailRequired`，插件保留该项。主推理收到两段文本和结束帧，TUI 显示完整答案。[TLS 对照](kiro-cli-tls.md)未发现 KAS 形态变化。
- `--use-device-flow` 下，`--license free`、`--social google` 和 `--social github` 实际都使用 Builder ID start URL，依次访问区域 OIDC 的 `/client/register`、`/device_authorization`、`/token`。`--license pro` 加自定义 Start URL 和 region 后另有 `ListAvailableProfiles`。不能把这四次启动当成四套已验证身份。插件的 Google（通道 ID `oauth`）及 GitHub 浏览器授权未实测。合成登录后 KAS 主请求没有 `TokenType`，但包内 `acp-server.js` 仍有 `IdC → SSO_OIDC` 映射；未验证真实身份元数据，不据此删除插件两个 AWS 通道的 `TokenType`，也不改变授权流程。

### 多轮与分支

- 四次独立 TUI 只预批 `read_file`。mock 第一轮并列返回两个调用，第二轮返回第三个调用，均读取工作区内的合成文件。三次主请求共用 `sess_` 会话、根与 `agentContinuationId`。当前消息按 ID 回传 `success` 和文本，上一批结果进入下一轮用户历史；助手历史同时带 `toolUses` 和 `reasoningContent.reasoningText` 的文本与签名。[脱敏夹具](../../backend/crates/stravia-vendor-kiro/kiro-cli-turns.json)用合成标签替换正文与标识，不据此推断工具的实际调度并发度。
- 两次 `acp --agent-engine=v3 --workspace-trust=untrusted` 都声明 `sessionCapabilities.fork._meta.kiro.messageId`。父会话完成两轮后，将第一轮 `turnEnd` 对应的 `messageId` 传给 `session/fork` 的 `_meta.kiro`，再发两轮子请求、第三轮父请求，最后 `session/load` 子会话并再发一轮。六次均 `end_turn`，共用根但分支 ID 不同，续接 ID 每轮不同。子会话仅继承第一轮及其签名，不含父第二轮；父会话不见子消息，子重载后仍有两轮子历史。夹具 `prior` 按主请求从 1 编号，不计系统消息对。父 effort 为 high，子为目录默认 medium。
- 本版 TUI 的回退命令是 `/rewind`，未找到独立 `/fork` 命令。两次实测从第二个提示处回退后提交替代消息，根不变，分支轮换，旧第二轮回答和签名被裁掉。重启 `chat --v3 --resume` 后仍走分支；一次在答案显示后立即结束进程，恢复时末条助手记录不完整，因此签名重放断言取自完整结束的 ACP 样本。
- 插件不操作 CLI 会话，历史由宿主提交。`trajectory_epoch == 0` 保持原 `sess_` 根；非零世代使用宿主 `execution_session_id` 作 UUIDv5 派生输入而非裸发。显式分叉且线程亲和标识变化时，`fork_session` 优先从当前根和线程标识派生子 ID。同线程回退时，宿主以 `atomic_lineage_branched` 标记分叉，插件从当前根和 `atomic_admission_id` 派生稳定的 UUIDv5，重试不再换号。分支 ID 随会话检查点继承，根轮换后不沿用旧分支。此派生规则是本地隔离策略，不是对 CLI 内部算法的推断。

## 2026-12-20：3.13.0 本地 TUI 与工具续接

[默认安装脚本](https://cli.kiro.dev/install)的 `stable` [发布清单](https://prod.download.cli.kiro.dev/stable/latest/manifest.json)指向 [3.13.0（12 月 18 日发布）](https://kiro.dev/changelog/cli/3-13/)。[Linux x86_64 GNU 包](https://prod.download.cli.kiro.dev/stable/3.13.0/kirocli-x86_64-linux.tar.gz)的 SHA-256 为 `d7a4507e621ed295be888c23b51107d1d2f1ec8e5e1b221a59fad7c3e987ac15`，与清单相符。用包内 `install.sh --no-modify-path` 安装到临时 HOME，`kiro-cli --version` 返回 3.13.0。客户端运行在仅启用 loopback 的独立用户、网络和挂载命名空间，使用隔离的 XDG 目录、工作区、测试 CA 和不转发的 HTTPS mock。设备登录、目录、额度和 AWS EventStream 响应均由 mock 合成。

- 两次独立 V3 TUI 会话的目录、额度、主推理请求脱敏后头序与固定值一致。相对旧插件，两个 UA 都包含 `KiroCLI/3.13.0 KAS/0.66.179` 和 `md/appVersion-3.13.0`。`user-agent` 还包含 SDK 格式、系统、Node 和 API 信息：推理为 `api/kiroruntime#1.0.0 m/N`，目录与额度为 `api/kirocontrolplanebearer#1.0.0 m/N,E`。额度 `amz-sdk-request` 的 `max=1`，其余两项 `max=3`。具体值见 [HTTP 夹具](../../backend/crates/stravia-vendor-kiro/kiro-cli-http-contract.json)。非交互式的 `acp-client/kiro-cli-non-interactive` 与 TUI 不同。插件仍按账号标签需求在额度查询中额外请求 `isEmailRequired`，不把设备登录样本推及所有认证通道。
- 主调用仍为 `POST /`、`KiroRuntimeService.GenerateAssistantResponse`。另一次 TUI 只允许读取临时工作区中的合成文本；mock 返回 `read_file` 后，下一次请求历史带 `toolUses`，当前消息带同 ID、`success`、文本结果，随后终端显示合成回答。该实验没有使用 Claude Code 或生产服务，不能证明线上模型接受请求。
- 对比两次 TUI、两次非交互及一次工具会话各三个操作的同连接 ClientHello，15 份样本的密码套件、扩展顺序与固定内容、组、签名算法、版本和密钥共享组及长度与 [3.4.0 参考样本](kiro-cli-tls.md)一致。SNI 由 `localhost` 改为实际地域域名，扩展长度分别为 31（runtime）和 34（management）；TLS 1.3，未协商 ALPN。保留原 shape 和 revision，离线验证原夹具仍使用 `localhost`。

## 2026-12-12：3.10.2 隔离登录、推理与会话分叉

[默认安装脚本](https://cli.kiro.dev/install)使用 `stable`。[latest manifest](https://prod.download.cli.kiro.dev/stable/latest/manifest.json) 和 [2026-12-10 发布说明](https://kiro.dev/changelog/cli/3-10-2/) 均指向 **3.10.2**。[Linux x86_64 GNU 包](https://prod.download.cli.kiro.dev/stable/3.10.2/kirocli-x86_64-linux.tar.gz)从 `stable/latest` 下载，SHA-256 与清单相符（`af99870412f40defdf81024a55464e7a6844d22840cc206fa87edb552d5e22d0`），解包后 `--version` 为 3.10.2。KAS 的目录、额度与推理请求中两个 UA 的版本字段均为 `KiroCLI/3.10.2 KAS/0.66.159`。本次仅更新版本字段，不以 ACP 推断 TUI 的其他头、直连或 TLS 行为。

- 在独立网络命名空间只启用 loopback，使用临时 HOME、XDG 目录、空工作区、进程级测试 CA 和不转发的本地 HTTPS mock。官方 CLI 设备登录走 AWS OIDC，依次收到 `/client/register`、`/device_authorization`、`/token` 的合成响应，随后 `GetUsageLimits`，登录退出码为 0。`chat --v3 --no-interactive --trust-tools=` 使用此次测试登录，目录与额度均由 mock 提供，主推理 `GenerateAssistantResponse` 收到两段文本并成功输出 `hello world`。不据此声明已验证社交登录、真实账户、实际模型可用性或线上授权。
- 使用同一官方 `kiro-cli acp --agent-engine=v3 --workspace-trust=untrusted` 和独立测试客户端，`initialize` 返回 `sessionCapabilities.fork`。`session/new` 后设置合成目录模型与 `effortLevel=high`。父会话第一轮完成后执行 `session/fork`，依次继续父第二轮、子第一和第二轮、父第三轮。五次主请求都是 `GenerateAssistantResponse`，分别收到本地 AWS EventStream 的带签名 `reasoningContentEvent`、两段 `assistantResponseEvent` 和含用量及 `END_TURN` 的 `metadataEvent`。五次 ACP 均输出合成推理、完整文本及 `end_turn`，没有执行工具。续轮 history 带 `reasoningContent`。
- 父子 `conversationId` 不同且分支内稳定，共享父 `rootConversationId`；五个 `agentContinuationId` 各不相同。子首轮只继承检查点、不含父第二轮，子次轮有自己的上一轮，回到父会话时未混入子消息。父 effort 保持 high，子使用合成目录默认 medium。**插件边界**：Wasm 不提供 ACP 会话管理；宿主提交检查点历史，父子继承同一 `client_conversation_id` 作为根。仅当宿主明确标记 fork 且当前线程与来源线程的作用域标识不同时，插件才以根 UUID 和当前线程标识派生稳定子会话 ID。普通请求仍以根作为当前会话，传输亲和键本身不会替换根。契约还覆盖不同根复用同一线程标识时的隔离、签名回放、独立强度和流式返回。
- 在合成目录同时声明 `thinking.type` 支持 `adaptive/disabled` 和 effort 的情况下，V3 实发 `additionalModelRequestFields` 同时含 `thinking.type: adaptive` 及 `output_config.effort` 或 `reasoning.effort`；仅有 `adaptive/between_tools` 则没有附加 `thinking`。插件按已同步的模型能力发送这两个控制。另测 ACP 单独关闭 thinking 会保留先前选定的 effort；Stravia 的单一 `none` 档没有独立强度，只发送 `disabled`，不臆造 effort。

## 历史调研（2026-11-18 起）

下文分开记录官方 SDK 的合成请求、完整 KAS 的隔离执行、2.35.1 的线上成功以及 3.4.0 重新授权前后的线上请求。它们不能相互替代。

### 2026-11-20 effort 与思考开关抓包

指定的 `kiro-cli` 路径在本次运行时报告版本为 **3.5.0**，不是目录名中的 3.4.0。使用本机 loopback HTTPS 解密代理，只保存模型 ID、能力 schema 和推理控制；不保存认证头、profile、会话 ID、提示正文或完整流量。后续生成探针在代理收到请求时返回本地错误，不转发生成请求；这些捕获证明客户端发出的字段，不证明上游接受或成功生成。

- `ListAvailableModels` 实际返回 HTTP 200。`claude-sonnet-5.5` 的 effort 为 `low/medium/high/xhigh/max`，`thinking.type` 仅声明 `adaptive/between_tools`，不能据此提供关闭档。`claude-haiku-5.5` 声明同样的 effort 和 `adaptive/disabled`；`claude-sonnet-5` 等模型也声明开关。能力按 schema 判断，不硬编码型号。
- CLI 的 `--effort high` 在 `GenerateAssistantResponse` 分支发出 `additionalModelRequestFields: {"output_config":{"effort":"high"},"thinking":{"type":"adaptive"}}`。同次调查还观察到新版 `/v1/responses` 分支，控制为 `reasoning: {"type":"adaptive","effort":"high"}`，`--effort max` 发出 `effort: "max"`。插件本次仍使用原有 `GenerateAssistantResponse`，没有切换传输协议。
- 真正的 TUI 中执行 `/reasoning claude-haiku-5.5 thinking=off` 后提交短提示，捕获到 `/v1/responses` 的 `reasoning: {"type":"disabled","effort":"medium"}`。`chat.enableThinking` 不是该模型的推理开关；不能用它替代 `/reasoning` 验证。
- Stravia 沿用统一规范：可关闭的模型在 `reasoning_efforts` 中加入 canonical `none`，Core 自动生成 `off → Effort("none")`。私有编码器将该值转为 `thinking.type: "disabled"`，而非非法的 `output_config.effort: "none"`；仅原生声明 `reasoning.effort: "none"` 的模型才按原字段发送。前端与 Core 一样认可模型显式声明的 effort，不再仅因协议为私有值而拒绝映射。

### 交互式 TUI 实测

在伪终端中启动原版 Linux x86_64 CLI，打开真正的 TUI 后用键盘提交两个短提示。没有调用 `kiro-cli acp`，也没有使用 `--no-interactive` 或 `--output-format stream-json`。CLI 内部启动 KAS（进程入口名仍是 `acp-server.js`，UA 包含 `acp-client/kiro-cli`）；这不表示测试外部 ACP 客户端。在 Node 序列化的 HTTP/1.1 请求头和请求体边界读取字段，保留头名、顺序、允许列出的值与请求形状；不保存 bearer、账号、会话 ID 原值、工具文件正文或系统提示。运行使用临时工作区与 copy-on-write 登录目录，登录由官方 CLI 处理。

- 两次主推理均向 `runtime.us-east-1.kiro.dev` 发 `POST /`、`x-amz-target: KiroRuntimeService.GenerateAssistantResponse`，HTTP 200；`ListAvailableModels` 与 `GetUsageLimits` 均向同区域 `management` 主机发 `POST /` 并返回 200。三类响应均使用 TLS 1.3，未协商 ALPN。额外观察到 `GetUserPreference`、`GetFeatureConfiguration`、`InvokeMCP` 和 `simple-task` 会话标题请求，属于客户端初始化或界面辅助功能，插件不补发。
- 主推理的实际字段顺序为 `content-type`、`x-amz-target`、`content-length`、`x-amzn-kiro-client-attribution`、`x-amzn-kiro-mode-identifier`、`x-amzn-kiro-fallback`、`x-amz-user-agent`、`user-agent`、`host`、`amz-sdk-invocation-id`、`amz-sdk-request`、`x-amzn-kiro-attempt`、`Authorization`、`Connection`。TUI 值为 `kiro-cli`、`vibe`、`0;max=0`、`attempt=1; max=3` 及 `1;max=3`；这与自定义 ACP 客户端曾发出的 `unrecognized`、`default-v2` 不同。同一 TUI 关闭代理后，目录、额度、主推理和工具续接仍使用 HTTP/1.1，均为 `Connection: keep-alive`；其余头名与顺序未变。走环境 HTTPS 代理时该逐跳字段为 `Connection: close`。插件保留直连的 `keep-alive`。
- 直连工具实验记录了三次主推理，均为 HTTP 200，响应流完整结束：先收到 `read_file`；下一请求的当前用户消息带同一 `toolUseId`、`status: "success"` 和 text block；等工具续接响应结束后，在 TUI 键入第二轮，调用和结果进入 history，第一轮助手回答包含测试文件内容。工具续接复用 continuation ID，第二轮换新 ID。另一次在前一轮收尾时送入下一条输入，仍观测到沿用旧 ID；不把输入排队行为当成新轮协议。
- body 是 `conversationState`、`profileArn`、`agentMode: "vibe"`；state 使用 `chatTriggerType: "MANUAL"`、`agentTaskType: "vibe"`、`origin: "KIRO_CLI"`、指定模型、相同的 `conversationId` / `rootConversationId`，以及每个独立用户轮次的 `agentContinuationId`。第二轮 history 包含第一轮的用户与助手消息。官方 TUI 在 history 前面加自己的启动消息并携带内置工具；Stravia 只发送请求方提供的上下文和工具。
- TUI 使用浏览器登录分支，带 `profileArn`，不带 `TokenType: API_KEY`。插件的 OAuth 通道对齐 TUI 的双 UA、attribution、模式和尝试字段；实际重试仍由 Stravia 宿主管理。独立 API 密钥通道发送 `TokenType: API_KEY` 和 opt-out，不带 `profileArn`，保留 Stravia 标识与一次 SDK 尝试。两条通道均不读取浏览器或 CLI 登录态。

#### Stravia 的 OAuth 授权边界

[Kiro 官方认证说明](https://kiro.dev/docs/getting-started/authentication/)公开的是 Kiro 自有客户端的浏览器登录和 device flow。[官方 CLI API key](https://kiro.dev/docs/getting-started/authentication/#api-key-authentication-cli)面向无交互使用。设备授权、刷新和推理所用的上游协议没有面向第三方的稳定性承诺；是否允许设备登录、发行哪个 profile、是否有权使用模型，由账户和组织策略决定。

旧版 HTTP 夹具以 3.4.0 直连 TUI 脱敏请求为基线，仅将 CLI、KAS 版本替换为 3.10.2 本地 mock 观测值；现已更新至上文的 3.14.0 TUI 样本。Wasm 契约覆盖设备授权、刷新及区域路由，网关验收对照 OAuth 分支的 HTTP 字段顺序与 JSON 形状。设备授权契约使用合成凭据，不是实际账户授权。插件不再提供 API key 通道；下文的 API key 记录仅是历史实验和协议对照。

#### 四种设备码通道

原生 CLI 设备菜单有 Google、GitHub、AWS Builder ID 和 Your Organization（AWS IAM Identity Center）。外部 IdP 使用浏览器回调而不是设备码，不属于这四种通道。Google 与 GitHub 走 Kiro 的社交端点，分别发送 `loginProvider: Google` 和 `loginProvider: Github`。

AWS 两种通道使用区域 [SSO OIDC](https://docs.aws.amazon.com/singlesignon/latest/OIDCAPIReference/Welcome.html) 的 `/client/register`、`/device_authorization`、`/token`。Builder ID 使用 `us-east-1` 和 `https://view.awsapps.com/start`；实测注册和创建授权均返回 HTTP 200，AWS 返回的是 `view.awsapps.com` 验证链接，不应由客户端猜测。IAM Identity Center 的区域与 Start URL 由用户填写；Kiro profile 通过 management 的 `ListAvailableProfiles` 选择，`optInFeatures.deviceCodeSignIn.toggle` 禁用的 profile 不会被选中。客户端注册密钥只用于 AWS OIDC，不发送给 Kiro management。尚未用真实账户完成 AWS 授权、刷新或组织 profile 验收。

#### 设备登录链接去掉 Google 预选

在隔离的 HOME 与终端运行官方 `kiro-cli login --use-device-flow`，选择 `Use with Google`。CLI 生成 `https://app.kiro.dev/account/device?user_code=<本次设备码>&login_provider=<Google 预选值>`。仅删除 `login_provider`，保留原来的 `user_code` 并让 CLI 继续等待。用独立 Chromium 会话打开修改后的链接，确认转到 `app.kiro.dev/signin`（HTTP 200），仍携带 `user_code`，同时显示 Google 和 GitHub 选项。

这仅移除浏览器的 Google 预选，不重新创建设备会话，也不改变 Kiro 的账户或组织策略；未验证 GitHub 可否完成从 Google 分支发起的会话。

在同版原生 Linux CLI（ELF Build ID `4294d03b1cc66f54e058ce9f43a340e5ababde07`）的 `/oauth/device/authorization` 与 `/oauth/device/poll` 路径引用（`0xaf3a657`、`0xb011824`）追踪 HTTP 构造：两者 `Content-Type: application/json`、`User-Agent: Kiro-CLI`、`clientId: Kiro-CLI`。启动额外发送 `loginProvider: Google`，轮询发送一次性 `deviceCode`。`/refreshToken`（`0xa276ee7`）用相同头与 `refreshToken` 请求体；官方 token 解析器包含 `accessToken`、`expiresIn`（秒）和 `profileArn`。

使用上述启动参数向 `prod.us-east-1.auth.desktop.kiro.dev` 发出的请求返回 HTTP 200；启动响应提供 `expiresInMilliseconds` 和 `intervalInMilliseconds`。原生轮询分支（`0xb012f39`）只以 `authorized` 为成功，`0xb01298a` 解析 `expiresIn`，`0xb01303e` 在字段缺失时回退到 3600 秒。插件保留相同规则；刷新缺少新 refresh token 或 profile 时沿用已授权的值。验证探针不输出设备码或令牌，未完成新的真实账户授权和刷新。

### 对照：3.4.0 重新登录后的外部 ACP 线上回合

使用官方 `kiro-cli acp --agent-engine=v3 --auth-method=cli`，通过 `session/new` 建立会话并选择 `qwen3-coder-next`。仅允许读取临时工作区中的一个测试文件。模型目录与 `GetUsageLimits` 均为 HTTP 200。服务实际返回 `usageBreakdownList`，其 `resourceType: "CREDIT"` 标为 `unit: "INVOCATIONS"`，同时具有整数和高精度 usage / limit。只记录字段和单位，不公布账户、余额或订阅身份。

同一主会话三次 `GenerateAssistantResponse` 均为 HTTP 200：第一步产生 `read_file`；工具完成后第二次请求携带匹配的 `toolUseId`、`status: "success"` 与 text block，模型答对文件中的测试串。第二次用户输入要求不读文件而复述；第三次请求将工具调用和结果都放入 history，模型没有再使用工具，正确复述。两次用户输入均以 `end_turn` 完成。脱敏 ID 比较确认：三次主请求保留同一 `conversationId = rootConversationId`；工具续接不换 `agentContinuationId`，新一轮才换。另观察到官方客户端的一次独立 `simple-task` 辅助请求（独立 conversation ID、共享 root）；不属于主模型的三次调用，插件不模拟此后台行为。

成功连接协商 TLS 1.3、未协商 ALPN；另有[七次公网 ClientHello 实测](kiro-cli-tls.md#已授权的公网-tls-验证)与插件使用的参考样本一致。Google 登录分支请求携带 `profileArn`，未携带 `TokenType: API_KEY`。这次自定义 ACP 客户端的推理头是 `x-amzn-kiro-client-attribution: unrecognized`、`x-amzn-kiro-mode-identifier: default-v2`、`x-amzn-kiro-fallback: 0;max=0`、`amz-sdk-request: attempt=1; max=3`、`x-amzn-kiro-attempt: 1;max=3`；目录 SDK 最大尝试数为 3，额度为 1。这仅是 ACP 对照，不是插件 OAuth 请求的目标；上述线上 200 **不是**插件连接的线上验收。

### 3.4.0 重新登录前的线上请求

使用校验过的 Linux x86_64 `kiro-cli 3.4.0`、KAS `0.66.111` 和 Node `22.23.4`，在临时目录以 `chat --v3 --output-format stream-json --model qwen3-coder-next --trust-tools=fs_read` 要求读取单个测试文件。官方 launcher 负责读取登录状态；在其 Node HTTP 请求边界采集字段名、顺序、非敏感取值及响应状态。不保存 bearer、profile ARN 值、可重放 ID、系统提示、文件正文或 TLS 解密材料。TLSv1.3、无协商 ALPN 是此次公网连接观测；完整 [ClientHello](kiro-cli-tls.md) 从同版本隔离连接获取。

- 目录及额度分别向 `management.us-east-1.kiro.dev` 发送 `ListAvailableModels` 和 `GetUsageLimits`，均为 `POST /`；Google 登录分支发 bearer 和 `profileArn`，**没有** API-key 分支的 `TokenType: API_KEY`。两者均返回 HTTP 400，无可用余额。
- 推理向 `runtime.us-east-1.kiro.dev` 发送 `KiroRuntimeService.GenerateAssistantResponse`，body 顶层为 `conversationState`、`profileArn`、`agentMode`；`currentMessage` 中的模型为 `qwen3-coder-next`。官方 CLI 两次尝试均收到 HTTP 403 `AccessDeniedException`（`The bearer token included in the request is invalid.`）。因此未产生线上工具成功回执或第二轮答案。
- 该推理分支在请求 API 层观察到的顺序为 `content-type`、`x-amz-target`、`content-length`、`x-amzn-kiro-client-attribution`、`x-amzn-kiro-mode-identifier`、`x-amz-user-agent`、`user-agent`、`host`、`amz-sdk-invocation-id`、`amz-sdk-request`、`x-amzn-kiro-attempt`、`Authorization`。Node 在封包时还可加入连接头。双 UA 包含 CLI、KAS 与 ACP client 版本/身份；额度的 SDK 最大尝试数是 1，模型目录和此次推理是 3。不要把这一组登录头当作 API-key 分支的固定字段。
- 原生账号环境中，`chat --v3 --list-models` 报 `Not logged in`，官方 `acp --agent-engine=v3 --auth-method=cli` 也在 `session/new` 报未登录。有效浏览器会话应交由 CLI 自行复用；失效令牌不能靠复制登录库恢复，CLI 登录不能换算为 Stravia API key。按[官方认证方式](https://kiro.dev/docs/getting-started/authentication/#api-key-authentication-cli)重新授权或配置有资格账号的 API key，不从 CLI 缓存抽取令牌。

隔离服务的工具与多轮行为边界见[Vendor 插件设计](../design/vendor-plugins.md#kiro--kiro)；[额度映射](kiro-cli-credits.md)及 UI 验证使用合成数值，不代表该账号余额。

### 2.35.1 官方 CLI 真实服务探针

主代理经用户授权在空目录执行 `kiro-cli chat --v3 --model qwen3-coder-next --trust-tools= --no-interactive`，一次短文本返回 `KIRO_OK.`；stdout/stderr 观察到 `[KRS] GenerateAssistantResponseCommand done totalEvents=10`。这证明该次 CLI 调用获得了结果，但不证明 Wasm 中的 API key 可用，也不能证明 3.4.0 的线上请求格式或其他账户的模型可用性。

### 结论

- 官方 [3.4.0 更新日志](https://kiro.dev/changelog/cli/3-4/)是 2026-11-16 发布；[3.0.0](https://kiro.dev/changelog/cli/3-0/)起符合条件的主机新交互会话及新 ACP 客户端默认 V3，已有 ACP 客户端按文档保留 V2。
- 3.4.0 V3 KAS 静态默认模型操作是 `GenerateAssistantResponse`。提取 SDK 对 loopback 的实际请求为 `POST /`、`X-Amz-Target: KiroRuntimeService.GenerateAssistantResponse`，而非 schema 注解的 `/generateAssistantResponse`。特性实验 `AB_CREATE_RESPONSE_API=create_response` 可切换主调用至 `CreateResponse`，不能断言所有环境都走默认分支。
- 模型目录使用独立 management 客户端；实测为 `POST /`、`X-Amz-Target: KiroControlPlaneBearerService.ListAvailableModels`，JSON body 含 origin 和可选 nextToken。模型 ID 应来自账户实际目录。官方[模型目录](https://kiro.dev/docs/models/)列出 Qwen3 Coder Next；上述 2.35.1 探针只证明这次调用可用，不代表其他账户或区域。
- CLI/ACP 是客户端到本地进程的协议；本节分析的是 KAS 到上游的私有协议，不是 ACP JSON-RPC。官方文档不承诺该上游协议稳定。

### 3.4.0 KAS 上游静态证据

#### 区域与端点

生成客户端与路由函数分别解析 `management` 和 `runtime`：商业 AWS 分区按 `https://management.{region}.kiro.dev` 和 `https://runtime.{region}.kiro.dev` 拼接；无有效区域时回退 `us-east-1`。显式 region override 优先，其次 profile ARN 第四段区域、再其次 identity 的 region；显式 endpoint override 替代对应主机。GovCloud 也走 `*.{region}.kiro.dev`；隔离分区代码使用 `https://kiro-{management|runtime}.{region}.{dnsSuffix}`，不能一概硬编码商业主机。

API key 没有显式区域且未同时指定两个端点时，代码通过 management `GetProfile` 探测，候选依次为 `us-east-1`、`eu-central-1`、`us-gov-east-1`、`us-gov-west-1`；显式 region 不需探测。区域是账户/登录路由信息，不应从模型名字推测，也不应对未获授权的区域发探测请求。

#### 认证、登录与头

KAS 两个客户端以 identity 的 `accessToken` 创建 Smithy bearer token；发起 API key 操作还注入 `TokenType: API_KEY`。静态映射还包括 `IdC → SSO_OIDC`、`external_idp → EXTERNAL_IDP`、`machine_token → KIRO_MACHINE_TOKEN`；只有 authMethod 已知才添加对应头。`profileArn` 是可选账户字段：API key 的 `EnvAuthProvider.resolveIdentity()` 明确返回空 profile ARN，已登录组织身份可以有 profile ARN。不要将某用户 profile ARN、请求 ID 或机器标识硬编码或复用。

[官方认证文档](https://kiro.dev/docs/getting-started/authentication/)描述最简单的受支持用户登录：`kiro-cli login`，选择 GitHub、Google 或 AWS Builder ID 并在浏览器完成授权；远程设备流显示 URL 和一次性代码，组织管理员可限制设备流。组织 IAM Identity Center 登录需要管理员给出的 Start URL 和身份目录 AWS Region；外部 IdP 使用工作邮箱或 Kiro Start URL。该流程由官方 CLI 处理，不意味着可照搬本地令牌或实现未经授权的身份伪装。自动化的官方替代方案是有资格账户在 app.kiro.dev 创建 API key，在非交互 CLI 设置 `KIRO_API_KEY`；企业可能需要管理员启用，API key 的许可范围和账户计划以官方文档为准。KAS 环境变量分支的行为不应等同于完整 CLI 的认证优先级，后者以官方文档为准。

尽管 `GenerateAssistantResponse` schema 把 `agentMode` 标注为 `x-amzn-kiro-agent-mode`，提取 SDK 实际将它和 `profileArn` 都序列化在 JSON body；没有观察到该 agent-mode header。响应 `x-amzn-kiro-conversation-id` 是服务端会话标识。SDK 重试中间件为一次调用创建 `amz-sdk-invocation-id`，重试时沿用该 ID，并更新 `amz-sdk-request: attempt=…; max=…`；响应的 `x-amzn-requestid` 等是服务端每次请求的诊断 ID，与会话 ID 不同。相关中间件也存在省略重试头的配置，不能称所有请求都必带这些头。代码还存在按条件设置的 opt-out、客户端归属和模式标识等头，不应把测试专用 execution/session headers 或客户端指纹当成通用认证要求。

#### 模型目录

尽管 schema 将模型目录标为 `GET /List-Available-Models` 及 query 参数，提取 SDK 实测走 AWS JSON 协议，`POST /` body 包括必需 `origin`，以及可选 `maxResults`、`nextToken`、`profileArn`、`modelProvider`。KAS 实际调用传自身 origin、非空 profile ARN 和上页 nextToken；没有显式传 maxResults 或 modelProvider。响应为 `models`、可选 `defaultModel` 和 `nextToken`；它按页累加有 `modelId` 的模型，提取 `modelName`、描述、provider、token limits、状态以及可选 effort schema 等，并取第一个有效 default model。KAS 限制最多 10 页，触顶可能丢弃后续页；实现分页不能把第一页当完整目录。

3.4.0 KAS 的 `Model` schema 用 `supportedInputTypes` 声明输入，没有同名的输出字段。插件映射 `TEXT` 和 `IMAGE`；目录提供输入声明时，输出按插件事件流的实际能力投影为 `text`。`additionalModelRequestFieldsSchema` 中的 `properties.output_config.properties.effort.enum` 优先于 `properties.reasoning.properties.effort.enum`，同步时保留可用值和来源路径。推理把所选值写回对应的 `additionalModelRequestFields` 子字段，不把 `thinking.type` 当作推理强度。

静态追踪的 origin resolver 将客户端名 `kiro-cli`、`kiro-cli-non-interactive` 映射 `KIRO_CLI`，`kiro-ide`、`kiro-vscode` 映射 `AI_EDITOR`；未识别情况通常回退 `AI_EDITOR`，web 客户端和其他模式存在其他分支。目录调用取得 server origin；请求消息取得其配置的 getOrigin。下方独立 SDK 测试中的 origin 是手动传入，不能作为 CLI 默认值的动态证明。

#### 生成请求与流

Runtime schema 将操作标注为 `POST /generateAssistantResponse`，但实际 SDK 序列化为 `POST /`；请求对象必需 `conversationState`，其 `currentMessage` 与 `chatTriggerType` 必需，另有 `conversationId`、`history`、`rootConversationId`、`agentContinuationId`、`agentTaskType` 等可选字段。KAS 构造器将最近消息作为 currentMessage、之前消息作为 history，并设 `chatTriggerType: "MANUAL"`。消息 union 是 `userInputMessage` 或 `assistantResponseMessage`；user 消息包含必需 `content` 和可选 `origin`、`modelId`、图像、文档及 `userInputMessageContext`（工具定义、结果等）。请求顶层另有可选 `profileArn`、`additionalModelRequestFields`、`systemPrompt` 和 `agentMode`。静态 KAS `buildRequestCommand` 传入这些字段；`system_field_injection` 实验默认 false，启用时才将首条 human 文本抽取为 systemPrompt。这里不是经过服务端验证的最小请求。

KAS 本地 canonical session ID 生成器产生 `sess_` 加 UUID；模型 conversation ID 取消息上下文，缺失时另生成 UUID，根 conversation ID 可回退该值。这些与每次 SDK invocation ID、服务端 request ID 作用域不同，不能将一个当成另一个。

输出是事件流，schema 列出 assistant response、reasoning、tool use/result、metadata、metering、context usage 和异常等事件；KAS 此操作专用中间件调用二进制事件流解析器，不能把 ACP 的 JSON Lines 当上游流。流失败、传输错误和服务端验证行为未通过真实请求验证。

### 提取 SDK 的 loopback 动态验证

使用 3.4.0 自带 Node，从 bundle 截取未修改的 SDK 和事件流中间件，追加独立驱动；临时 HOME、空工作目录、合成 API key、显式 loopback endpoint。此项实验使用进程网络 guard，阻止非 loopback socket、其他 DNS 和子进程；没有运行完整 ACP/KAS，请求参数均为手动合成输入。它不证明 CLI 默认参数或真实上游服务行为。

模型目录两次请求均为 `POST /`，`Content-Type: application/x-amz-json-1.0`、`X-Amz-Target: KiroControlPlaneBearerService.ListAvailableModels`、`TokenType: API_KEY` 及 bearer authorization；分页 token 放 body 而非 query。合成的脱敏交互如下（仅示意，非生产凭据或真实账号目录）：

```json
{"origin":"CLI"}
{"models":[{"modelId":"qwen3-coder-next","modelName":"Qwen test"}],"nextToken":"test-page"}
{"origin":"CLI","nextToken":"test-page"}
{"models":[{"modelId":"qwen3-coder-next","modelName":"Qwen test"}]}
```

生成请求同为 `POST /`，target 为 `KiroRuntimeService.GenerateAssistantResponse`；相同的 AWS JSON content-type、API_KEY token type 和 bearer authorization。SDK 添加 `amz-sdk-invocation-id`、`amz-sdk-request`、`user-agent` 与 `x-amz-user-agent`，其中用户代理含 SDK、运行环境和手工指定的 `KiroAgent 0.1.0`；不能据此推断完整 KAS 的默认 user agent。请求 body 脱敏示例（占位值非有效身份或会话）：

```json
{
  "conversationState": {
    "currentMessage": {"userInputMessage": {"content":"synthetic prompt","origin":"KIRO_CLI","modelId":"qwen3-coder-next"}},
    "chatTriggerType":"MANUAL",
    "conversationId":"<synthetic>"
  },
  "profileArn":"<synthetic>",
  "agentMode":"vibe",
  "additionalModelRequestFields":{"reasoning":{"effort":"low"}},
  "systemPrompt":"synthetic system"
}
```

stub 返回 `application/vnd.amazon.eventstream`，事件帧包含 `:message-type=event`、`:event-type=assistantResponseEvent`、`:content-type=application/json` 和 `{"content":"synthetic answer"}`；提取的官方中间件实际解码为 `{"assistantResponseEvent":{"content":"synthetic answer"}}`，同时读取 stub 提供的会话与请求响应头。该帧由本地 stub 合成，不是服务端输出；其他事件类型和真实网络分片均未动态验证。

### 完整 KAS ACP 到 loopback 的动态验证

直接运行 3.4.0 官方 KAS JS 和其自带 Node，以 ACP `initialize`（合成 clientInfo `kiro-cli`）、`session/new`、`session/set_config_option` 选择 stub 返回的 `qwen3-coder-next`、`session/prompt` 驱动；不是调用已提取的 SDK。使用临时 HOME、空工作目录和合成 API key，显式 `--endpoint` 与 `--control-plane-endpoint` 都指向本地 HTTP stub；分别设置 `--region=us-east-1`、`--region=eu-central-1` 均到达本地生成请求。进程及子进程位于 `unshare -Urn` 创建的独立用户及网络命名空间，仅启用 loopback；没有真实账号或非 loopback 出站。由于覆盖了 endpoint，这不能动态证明实际 US/EU 公网主机可用性。

两次均观察到：

- 模型目录请求为 `POST /`，target 为 `KiroControlPlaneBearerService.ListAvailableModels`，body 为 `{"origin":"KIRO_CLI"}`；该目录、模型名称及 ID 均由本地 stub 合成，不能据此声称真实账号可用。
- 生成请求为 `POST /`，target 为 `KiroRuntimeService.GenerateAssistantResponse`；`Content-Type: application/x-amz-json-1.0`、bearer 和 `TokenType: API_KEY`。请求还包含 `x-amzn-codewhisperer-optout: true`、`x-amzn-kiro-client-attribution: kiro-cli`、`x-amzn-kiro-mode-identifier: vibe`、`x-amzn-kiro-fallback: 0;max=0`、`x-amzn-kiro-attempt`、SDK invocation/retry 头，以及 SDK、KAS 版本和 ACP client 信息组成的 user-agent。这些是本次配置下观察值，不保证所有都是必需头。
- 请求 body 的顶层只有 `conversationState` 和 `agentMode: "vibe"`，无 `profileArn`、`systemPrompt` 或 `additionalModelRequestFields`。`conversationState` 包含 `chatTriggerType: "MANUAL"`、`agentTaskType: "vibe"`、`conversationId`、`rootConversationId`、`agentContinuationId`、`history` 和 `currentMessage`。实际测试中前两者等于 ACP 的 `sess_` 会话 ID；continuation ID 是独立值。当前 user 消息携带 `origin: "KIRO_CLI"`、`modelId: "qwen3-coder-next"`、提示文本及 `userInputMessageContext.tools`；history 包含 user 和 assistant 消息。这些字段和工具因配置、模式、上下文而变化。
- stub 返回空事件流，KAS 因空结果发起新的生成尝试；两次生成请求的 SDK invocation ID 不同，符合它们是不同调用而非同一 SDK 调用内部传输重试。主动结束会话，并未取得真实生成结果或验证上游认证。

### 公开 ACP 与未验证范围

[官方 V3 ACP 迁移指南](https://kiro.dev/docs/cli/v3/acp-migration/)描述客户端与本地 Kiro 进程之间按行 JSON-RPC 2.0 的通信，包括 `initialize`、`session/set_config_option` 和 `session/prompt`；这不是上游推理协议。[官方防火墙清单](https://kiro.dev/docs/privacy-and-security/firewalls/)是网络允许列表，不能单独证明请求路径或用途。

2.35.1 探针没有抓取线上请求；3.4.0 loopback 测试没有访问真实服务。真实服务要求的全部头、不同账号与区域的模型可用性、真实响应分片和错误行为，以及 Wasm 凭据与上游的兼容性，均未由这些实验确认。
