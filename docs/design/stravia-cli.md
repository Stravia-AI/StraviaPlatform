# Stravia CLI 与平台工具接入

Stravia CLI 是实验性功能。开启「个人设置 → 显示实验性功能」后，项目接入页才显示 Stravia CLI 页签，项目设置才显示「CLI 网页读取」。此偏好会同步到登录同一账号的其他设备。关闭此选项不会停用 CLI、改变项目配置或撤销登录。未保存的网页读取设置会保留到保存或取消。仍可批准或拒绝终端发起的登录，并在个人设置中撤销已授权设备。

工具执行见[平台工具与内置 Agent](agent-core.md)，现行身份见[管理用户与首次初始化](admin-auth-bootstrap.md)。选择 CLI 的原因见 [ADR-0116](../adr/0116-replace-inbound-mcp-with-cli.md)，用户、项目和密钥的计量边界见 [ADR-0117](../adr/0117-user-project-and-key-quotas.md)。该设计不以开放多用户登录为前提。

## 从接入到首次调用

`stravia` 是独立的 Rust 命令行客户端，不是 `stravia-server` 子命令，也不是开发用的 `stravia-tools`。提供 Linux GNU、macOS、Windows 三个系统的 x64 和 ARM64 原生二进制。项目「接入客户端」页用安装、登录、验证和可复制的 Agent 使用说明替换 MCP 页签。既有第三方客户端的模型配置、HTTP 扩展和透明注入继续工作，无需将对话模型接入 Stravia。

以下命令展示目标交互；输入文件只在显式指定时发送给所登录的实例。

```sh
stravia login
stravia status
stravia tools list --json
stravia tools describe StraviaRead
stravia read --file ./report.docx
printf '%s' "$REPORT_TEXT" | stravia read -
```

### 安装独立客户端

从 [Stravia Releases](https://github.com/Stravia-AI/StraviaPlatform/releases) 选择包含 CLI 的版本，下载 `stravia-cli-v<版本>-<平台>.<扩展名>`，例如 `stravia-cli-v0.7.20-linux-x86_64-gnu.tar.gz`（仅示例，不表示该版已发布 CLI）。版本不含前导 `v`，测试版保留 `-beta.N`。不需要下载 `stravia-server`、`stravia-desktop` 或安装脚本解释器。

| 系统 | x64（Intel / AMD） | ARM64（含 Apple Silicon） | 扩展名 |
| --- | --- | --- | --- |
| Linux GNU（glibc） | `linux-x86_64-gnu` | `linux-aarch64-gnu` | `tar.gz` |
| macOS | `darwin-x86_64` | `darwin-aarch64` | `tar.gz` |
| Windows | `windows-x86_64` | `windows-aarch64` | `zip` |

1. 核对下载文件与同版 `SHA256SUMS` 中的 SHA-256（Linux 用 `sha256sum`，macOS 用 `shasum -a 256`，PowerShell 用 `Get-FileHash`）。不一致就停止安装。
2. Linux / macOS 用 `tar -xzf <归档文件>` 解压；进入同名目录，执行 `mkdir -p "$HOME/.local/bin"` 和 `install -m 755 stravia "$HOME/.local/bin/stravia"`，确保 `$HOME/.local/bin` 在 `PATH` 中。macOS 使用 ad-hoc 签名，未经 Apple 公证；若 Gatekeeper 阻止启动，先核实来源，遵循本机安全策略，不要关闭系统保护。
3. Windows 用资源管理器「全部提取」，把 `stravia.exe` 放入自己的程序目录，将该目录加入用户 `Path`，重新打开终端。
4. 执行 `stravia --version` 和 `stravia --help`。首次运行 `stravia status` 应提示执行 `stravia login`，退出码为 `3`。登录后再次执行 `stravia status` 核对实例、身份和项目。

### 授权与退出

- `login` 指向一个 Stravia 实例。本机优先通过浏览器授权码回跳，支持无头终端的设备授权。Server 用户在实例登录并确认，Desktop 用户在原生应用内确认，不因请求来自回环地址而默认批准。确认时选择一个可访问的默认项目。CLI 不读取控制台 Cookie、管理员密码或上游 OAuth 凭据。
- 一次授权用于工具和日常管理。只保留一个实例的登录，不提供目录切换账号、实例或凭据的能力。凭据使用独立的、仅当前系统用户可读写的文件，不写入项目配置、命令输出和日志。对非回环 HTTP 地址仅警告、不要求再次确认：明文连接可能使第三方读取或篡改具有管理权限的授权和请求。
- 访问凭据短期有效，轮换续期，连续闲置 30 天失效。退出 CLI 或在控制台撤销该设备后服务端拒绝旧授权；改密、恢复管理员或账号停用也使旧授权失效。CLI 授权独立于发起批准的界面会话；Desktop 关闭期间服务不可达，不等于撤销授权。
- 每次操作按登录用户的现有权限和目标资源判断。社区版仍为单管理员，能在该用户环境执行已登录 CLI 的 Agent 可以行使该管理员的权限。命令确认用于防误操作，不构成 Agent 沙箱。项目工具入口也接受本项目的有效 API Key，但它不能替代 CLI OAuth 访问管理目录；反过来，CLI 授权不能替代模型请求的 API Key。

### 本机命令契约

- 在工作区执行 `task prepare:crates`、`cargo build --locked -p stravia-cli` 可构建独立客户端 `target/debug/stravia`（Windows 为 `stravia.exe`）。不需要先创建模型路由或 API Key。
- `stravia login` 默认连接 `http://127.0.0.1:23471`；自托管地址用 `stravia login --instance https://stravia.example` 指定，只接受 HTTP(S) 源。Server 默认尝试打开本机浏览器。指定 `--no-browser` 或浏览器启动失败时，在浏览器中打开标准错误显示的链接。若在另一台机器上批准后浏览器无法连接回环地址，请将地址栏中的完整回调 URL 粘贴到发起登录的交互式终端并按回车。回调 URL 含一次性授权码，请勿分享。CLI 同时等待本机回跳，以先收到的有效回调为准。
- `--timeout <秒数>` 控制等待时间，默认 300 秒，不延长实例的授权期限。拒绝、Ctrl+C 取消、超时或兑换失败不会覆盖原有登录。
- 无头终端使用 `stravia login --device --instance https://stravia.example`，在另一台设备打开标准错误中显示的地址，输入短码，核对身份并选择默认项目。`--device` 与 `--no-browser` 互斥。
- Desktop 使用 `stravia login`，端口不同时用 `--instance` 指定应用的实际地址。核对终端与应用中的八位核对码后，在应用内选择默认项目并批准，不需要浏览器。未设用户名时 JSON 中 `user.username` 为 `null`，文本显示用户 ID。退出应用后 CLI 报告不可达；在原地址重启后可直接执行 `stravia status`，无需重新批准仍有效的登录。
- `stravia status` 在线查询身份。登录和状态的 JSON 输出包括 `instance`、`user`、`default_project_id`、可访问项目 `projects`、`project` 和 `project_source`（登录默认项目为 `login`）。后续成功登录替换用户主目录下的 `.stravia-cli/credentials.json`，不保留其他实例的凭据。要在切换前撤销旧实例上的授权，先执行 `stravia logout`；撤销成功时删除本机凭据。
- `stravia --version` 和 `stravia --help` 可离线使用。登录、退出、状态和 `project bind` 的语法与帮助由本地提供，联网验证身份或执行这些操作不依赖业务目录。终端默认文本，管道默认 JSON；`--json` 和 `--text` 互斥。退出状态：`0` 成功，`1` 执行失败（含等待超时），`2` 命令行参数错误，`3` 未登录或登录已失效，`4` 授权或访问被拒绝。管理写入结果未知、已提交但后续失败、部分提交分别退出 `5`、`6`、`7`，请先核对实际状态，不要直接重试。警告和错误写到标准错误。

### 在线发现业务命令

登录后执行 `stravia commands` 查看当前可用的命令组、数量和示例。用 `stravia commands --group project` 或 `stravia commands --search create` 查看匹配的操作摘要；`stravia commands --all` 的管道输出包含 `instance`、`project_id` 和 `commands`（命令路径数组）。用 `stravia project --help`、`stravia tools call --help` 或 `stravia read --help` 查看当前用法。业务帮助和调用都需要连接实例；目录缓存仅在实例重新校验权限并返回 304 后复用，无法写入缓存不影响调用。发现和帮助不执行操作，也不提交文件、路径或调用正文。

直接运行 `stravia`、`stravia help` 或 `stravia --help` 时，客户端在短时限内查询当前项目可用的技能。离线、未登录或无法确认权限时不展示技能名称。`stravia skills list` 列出可见技能；`stravia skills show <slug> [path]` 默认查看 `SKILL.md`；`stravia skills pull <slug> --dir <目录>` 或 `stravia skills pull --all --dir <目录>` 只替换哈希不同的文件，不清理旧文件。请先检查技能来源和内容，再让 Agent 使用。

`GET /api/v1/cli/projects/{project}/skills` 要求项目 Key 与目标项目匹配，或 OAuth 用户有该项目的读取权。未安装提供者时返回 `null`，CLI 按实时命令权限过滤内置目录；已安装时返回 `skills` 元数据数组，追加 `?slug=<slug>` 只返回该技能及 `files`（相对路径到 UTF-8 内容）。空目录不触发回退，宿主对列表与单项读取分别授权。

OAuth 用户即使没有 `execute_tools` 也能查看已获授权的管理技能，但不能发现或执行项目工具。技能目录和 `StraviaRead` 的提供者按请求接收同一套授权信息：`project`、`project_feature`、`stats` 按目标项目检查；`provider`、`performance` 要求实例管理员及对应读取权，后者还要求 `observation` 读取权。项目 Key 不携带管理权限。

管理目录与项目工具目录分开获取。`GET /api/v1/cli/projects/{project_id}/commands` 只返回该项目可见的工具命令；没有工具权限时仍可发现和执行管理命令。两个目录均使用版本 2，不协商旧协议。目录只提供声明，不能指定本地文件或替代权限校验。

### 管理目录 v2 与单次审批

`GET /api/v1/cli/v2/catalog` 使用 CLI OAuth，按登录默认项目或显式 `project_id` 返回静态管理命令、任务和解析 schema 引用所需的 `components`。动态工具仍从项目工具目录发现。目录只用于发现，不授予执行权限。`stravia describe project update` 默认只列出操作骨架和参数。追加 `--schema request` 或 `--schema response` 查看单侧定义，`--schema <SchemaName>` 查看该操作引用的指定类型，`--full` 或 `--schema all` 查看完整定义。操作名或类型不存在时不下载完整目录。路径参数按顺序传入，项目范围由 `--project` 或当前项目确定；查询参数用连字符选项，例如 `--model-id`。

执行管理命令时，先用 `?command=stats&view=paths` 读取该组可见的命令路径，再用 `?command=stats+overview` 获取匹配的执行元数据。这样可以区分多级子命令和位置参数，资源 ID 不会被当作命令名发到目录。两个请求分别按身份和范围校验 ETag。组帮助可请求整个前缀；只有显式列举或旧实例拒绝新查询参数时才需要无筛选索引。

项目访问被拒绝或项目不可见时，CLI 统一返回 `project_access_denied`（退出码 `4`）。用 `stravia status` 核对档案，再用 OAuth 执行 `stravia project list` 核对可见项目。403 不能证明项目不存在。若使用 `STRAVIA_API_KEY` 而没有指定或绑定项目，CLI 返回 `project_required`（退出码 `4`，`suggested_cmd` 为 `stravia init`）。可用 `--project ID` 指定 Key 所属项目，或切回 OAuth 档案绑定已有项目。

`cli_auth_supported` 表示该静态 HTTP 路径是否接受 CLI OAuth，不代表旧版桥接命令的可用性。`request_body_required` 区分可省略正文与必填正文；`error_codes` 列出已声明的错误码。`shared_key_allowed` 为 `false` 时，个人密钥操作仍可用，但不能操作共享密钥。实际执行仍会检查目标资源和当前权限。

`provider copy` 和 `provider allowance-reset` 可用 `--idempotency-key <UUID>` 设置 JSON 正文的 `request_id`。新操作请使用新的 UUID v4。正文已提供 `request_id` 时，两者必须相同。结果未知时请先核对原操作，不要换一个标识重新提交。

`logs interaction-bundle`、`logs rejection-bundle` 和 `logs platform-error-bundle` 需要确认。用 `--output <新文件>` 兑换一次性票据并保存诊断 ZIP，或用 `--to-file <新文件>` 只保存票据 JSON。两者不能同时使用，也不会覆盖已有文件。票据和诊断内容可能包含敏感信息，请妥善保管。

读取现有 API 密钥明文时，CLI OAuth 不能自行批准。仅在你发起请求且密钥、项目和请求者均符合预期时批准。批准后，发起请求的 CLI 可以获取一次完整密钥。

1. 以 CLI OAuth 向 `POST /api/v1/cli/v2/approvals` 提交 `operation_id: api_key_reveal`、`target_key`（密钥 ID）和可选 `project_id`。只在内存中保留返回的 `credential`，不要把它放入 URL、日志或命令历史。
2. 在同一实例打开返回的相对地址 `verification_uri`，或使用桌面应用中的确认框。如果提交决定时登录失效，恢复会话后请重新核对并再次点击批准或拒绝，页面不会自动重发决定。请求者可用 `GET /api/v1/cli/v2/approvals/{id}/status` 查询 `pending`、`approved`、`denied` 或 `consumed`。请求五分钟内有效，实例重启即失效；多实例部署须将审批和执行发往同一实例。容量不足时，已拒绝或已消费的记录可能提前结束查询，不影响待处理或已批准的申请。
3. 仅在批准后，用同一 CLI 授权调用 `POST /api/v1/api-keys/{api_key_id}/reveal`，在 `X-Stravia-Approval` 头中携带 `credential`。保持 `project_id` 的值或省略状态不变，不发送正文。消费后即使响应丢失也不能重放。缺少审批返回 `STEP_UP_REQUIRED`，不匹配或已失效返回 `STEP_UP_DENIED`。

### Desktop 本机授权契约

`GET /api/v1/auth/state` 返回 `mode: "desktop"` 时，不打开 Server 批准页。请在本机打开 Stravia Desktop，保持应用运行并核对登录请求。

1. CLI 与 Server 登录一样生成 `state`、回环 `redirect_uri` 和 S256 挑战。向用户显示 `code_challenge` 的前八位作为核对码（不是登录凭据），再用 JSON 将下节第 1 步的六个参数提交到 `POST /api/v1/cli/desktop/authorize`。仅接受回环连接且不得携带 `Origin`。请求等待原生决定，最多 180 秒；可用 `expires_at`（Unix 秒）指定更早的截止时间。同时只能有一项待确认申请。Desktop 公开扩展路由返回统一错误体，冲突时为 HTTP `409`（`code=CONFLICT`），超时为 HTTP `410`（`code=GONE`）。CLI 按 HTTP 状态判断这两种结果。
2. 只有应用主窗口显示核对码、当前身份和可访问项目。确认核对码一致后选择本次登录的默认项目并批准；未发起登录或核对码不一致时请取消。关闭对话框同样拒绝。HTTP 请求不能提交决定，Desktop 不提供 `/api/v1/cli/authorize` 的浏览器批准接口，也不提供密码登录。
3. 原申请的响应直接返回 `{"redirect_uri": "…"}`，Desktop 不向回环地址发起网络请求。CLI 按 Server 契约核对原地址和 `state`，收到 `error=access_denied` 时结束，收到 `code` 时按下节第 3、4 步兑换、查询和退出。Desktop 退出会结束待批准申请，但不会撤销有效的 CLI 授权；重启后用原地址和有效凭据查询，无需重新批准。

### Server 本机授权契约

1. 客户端先独占本机回环端口，生成高熵一次性 `state` 和符合 RFC 7636 的 `code_verifier`，在浏览器打开实例的 `/cli/authorize`。查询参数为 `client_id=stravia-cli`、`response_type=code`、`redirect_uri`、`state`、`code_challenge_method=S256`、`code_challenge=BASE64URL(SHA256(code_verifier))`（无填充）。回跳地址只接受 `http://127.0.0.1:<port>/callback` 或 `http://[::1]:<port>/callback`，端口为非零、非默认的规范十进制值。不能带用户信息、查询参数或片段。
2. 登录后，WebUI 用同一查询串请求 `GET /api/v1/cli/authorize`，展示当前用户名和可读项目。用户选择项目并批准，或直接取消；WebUI 以同源、带 CSRF 的 `POST /api/v1/cli/authorize` 提交上述参数及布尔 `approved`、批准时必填的 `project_id`（JSON）。仅按服务端返回的 `redirect_uri` 回跳。客户端核对路径和 `state`；取消返回 `error=access_denied`，成功返回仅可使用一次、60 秒有效的 `code`。
3. `POST /api/v1/cli/token` 使用 `application/x-www-form-urlencoded` 提交 `grant_type=authorization_code`、`client_id=stravia-cli`、`code`、原样的 `redirect_uri` 和 `code_verifier`。成功响应含 `token_type=Bearer`、`access_token` 和以秒为单位的 `expires_in`（900）。授权码过期、已用、地址或校验串不匹配时不交付令牌。不得记录授权码、校验串或访问令牌。
4. `GET /api/v1/cli/me` 和 `POST /api/v1/cli/logout` 使用 `Authorization: Bearer <access_token>`，不接受控制台 Cookie 或 API Key。前者返回 `instance`（管理入口的外部 Origin）、`user: {id, username}`、`default_project_id` 和 `projects: [{id, name}]`。已删除或失权的登录默认项目仍保留原 ID，但不出现在可选列表；项目操作不能回退。后者成功返回 `204`，只撤销对应登录。凭据失效返回 `401`，无权限返回 `403`。

两种数据库的 0098 仅新增独立授权表和索引，不转换旧记录。沿用启动阶段「正在应用数据库更新」（`schema_migrations`，不定进度）和 SQLx 迁移事务；中断后未提交的结构随事务回滚。隔离库中已有一万条控制台会话时，单次执行该 DDL 并提交约用 12 ms（SQLite，`synchronous=FULL`）和 4 ms（PostgreSQL 17，`synchronous_commit=on`）；两库先回滚再提交均保留全部会话。该测量仅覆盖 DDL，不代表完整升级耗时。

### 续期与设备管理

- 浏览器、设备码和 Desktop 批准的登录可在多个终端共享。每次命令先在线核对身份，访问凭据到期时自动续期，不必再次批准。等待管理写入确认期间，其他终端续期后仍可继续；如果已换成另一登录，本次写入停止，请先执行 `stravia status` 核对身份。
- 同时发起多次登录时，只有最近发起的申请可替换当前登录。`stravia logout` 也取消之前尚在等待的登录申请。实例不可达或暂时出错时，保留本机登录；恢复连接后用 `stravia status` 核对。工具调用和管理写入不会自动重发，断线后请先检查执行结果或资源状态。
- 授权已撤销或闲置满 30 天时，命令退出码为 `3`，请执行 `stravia login` 重新批准。网络或服务故障退出码为 `1`。诊断只写入标准错误，不追加到 JSON。

- 授权码兑换及其他批准入口签发同一对凭据。除上述访问字段，还返回一次性 `refresh_token` 和该次登录的稳定 `device_id`（非秘密，不是用户 ID）。访问凭据到期前后均可向 `POST /api/v1/cli/token` 提交表单 `client_id=stravia-cli`、`grant_type=refresh_token`、`refresh_token`。成功时同时替换两种凭据，旧凭据立即失效。多个终端应在同一把本机文件锁内重读、续期并保存，不能用旧结果覆盖新登录。
- 最近一次签发、成功续期或通过访问认证后连续闲置满 30 天即失效。续期凭据过期、已消耗或设备已撤销返回 `400 invalid_grant`；用户已失效或凭据代次不符返回 `401 invalid_token`。此时重新批准；临时不可用不等于撤销。改密、管理员恢复或停用账号时，身份提供者须持久化递增凭据代次，重新启用也不得复用旧代次。普通控制台退出不改变代次。
- 个人设置 → CLI 设备按登录显示设备编号前十位、默认项目、登录和上次活动时间。`GET /api/v1/cli/devices` 只列出当前控制台用户尚有效的授权，返回数组，元素为 `{id, default_project_id, issued_at, last_used_at}`（时间为 Unix 秒，旧版无记录时为 `null`）。`DELETE /api/v1/cli/devices/{id}` 使用完整设备编号，撤销成功返回 `204`；未知或不属于该用户的授权均不可撤销。两者沿用控制台认证和写入保护，不接受 CLI 凭据。

0105 给现有授权增加可空字段及续期摘要唯一索引。已兑换的旧凭据仍按原短期限到期，不补发续期凭据。沿用 `schema_migrations` 不定进度与事务回滚；建索引扫描授权表，不重写其他业务表。在各含一万条 0098 授权的隔离库中，先回滚再提交，原记录均保留。两次测量中，提交（含 DDL）约 14–32 ms（SQLite，`synchronous=FULL`，表和索引所在库约 2.4 MB）与 6–23 ms（PostgreSQL 17，`synchronous_commit=on`，表含索引约 2.7 MB），不代表完整升级耗时。

### Server 无头终端授权契约

1. 终端用 `application/x-www-form-urlencoded` 向 `POST /api/v1/cli/device/code` 提交 `client_id=stravia-cli`。只向用户显示 `verification_uri`（实例的 `/cli/authorize?device`）和 `user_code`（两组各五位的短码）。`device_code` 是申请方独占的随机秘密，不能进入浏览器、日志或命令输出。`expires_in` 和 `interval` 单位为秒，分别为 600 和 5。
2. 用户在另一台设备打开验证页，登录后手动输入终端短码。WebUI 同源、带 CSRF，以 JSON 向 `POST /api/v1/cli/device/verify` 提交 `user_code`，取得规范短码、`request_id`、`username` 和可选 `projects`。核对实例、身份和短码，只批准自己发起的登录。向 `POST /api/v1/cli/device/authorize` 提交返回的 `user_code`、`request_id`、布尔 `approved` 和批准时必填的 `project_id`，成功返回 `204`。确认标识绑定申请和当前管理会话，不能跨请求使用。拒绝不需要项目。
3. 终端按 `interval` 以表单向 `POST /api/v1/cli/device/token` 提交 `client_id=stravia-cli`、`grant_type=urn:ietf:params:oauth:grant-type:device_code` 和 `device_code`。HTTP `400` 中 `error=authorization_pending` 继续等待，`slow_down` 将后续轮询间隔增加 5 秒；`access_denied` 表示用户拒绝，`expired_token` 表示申请已失效。除此两种等待状态外，失败均停止轮询；达到期限也停止。成功仅交付一次，与本机授权使用相同的令牌响应、身份查询和退出接口。

设备申请只在发起申请的 Server 进程中短期保存，重启、超时或完成领取后不能再用，需重新发起。已签发的登录不依赖申请表。Desktop 不提供上述入口。

## 项目与本地偏好

每次执行项目命令重新解析工作目录，不改写其他终端的当前项目。`status` 和项目操作结果明确目标实例、当前项目或其标识；`status` 另显示用户和选择来源。

1. `stravia status --project <ID>` 只在本次显式选择项目。否则选择最近的工作区绑定，同一工作区的 `--local` 优先于 Git 共享绑定。没有匹配绑定时使用登录默认项目。档案切换实例后须重新绑定。绑定保存在本机 `~/.stravia-cli/profiles.json`，不在项目中写入配置。
2. 运行 `stravia init` 或 `stravia project bind` 选择已有项目。Git 仓库默认按公共 Git 目录共享绑定，`--local` 仅绑定当前工作树。非 Git 目录的子目录继承绑定。脚本示例：`stravia init --project default --no-key`，替换已有绑定另加 `--yes`。
3. `--no-key` 使用登录身份，`--with-key` 从隐藏输入或标准输入录入已有项目 Key，`--create-key` 创建常规项目 API Key（不只限工具权限），非交互使用必须显式传入 `--yes`。同名冲突时不会覆盖旧 Key。凭据优先使用 `STRAVIA_API_KEY`，再按 `--profile`、`STRAVIA_PROFILE`、工作区绑定和默认档案选择。`stravia status` 显示凭据存放位置。

用户全局偏好写入 `~/.stravia-cli/config.toml`，只允许 `[tools]`。请使用不超过 64 KiB 的 UTF-8 普通文件，不使用符号链接。例如全局关闭网页读取和一个动态工具：

```toml
[tools]
web_fetch = false
"extension.example" = false
```

将 `[tools]` 下的 `web_fetch` 改为 `true` 可恢复网页读取和网页快照续读，`"extension.example"` 仍关闭。按工具原名设置 `StraviaRead = false` 会关闭整个读取工具。偏好对列表、说明、通用调用和快捷命令同时生效。全局文件无效时工具命令失败，不影响 `status` 或退出登录。

`web_fetch = false` 不影响本地文件、管道文本、非网页文件引用和任务查询。此时 CLI 在目录、说明和调用请求中携带 `X-Stravia-Disabled-Capabilities: web_fetch`，使实例隐藏网页说明并按快照来源拒绝网页续读和下载。此请求头只能收窄本次请求的能力，不保存偏好或授予项目权限。

`search = false` 关闭联网搜索、搜索来源及其报告和来源正文的续读、下载，不影响直接读取公开 URL 或检索项目对话。`history = false` 单独关闭对话目录、正文和检索。可在同一个 `[tools]` 表中组合这些偏好。实例通过全局命令目录的 `capabilities` 声明支持的名称；CLI 仅将关闭的子能力用逗号分隔放入同一请求头。快捷命令与 `tools call` 都受限；用 `StraviaRead = false` 可关闭全部读取入口。

`tasks = false` 关闭任务查询和 `--wait`，不阻止工具交接或改变已有任务的保留期。与网页偏好一样，CLI 通过 `X-Stravia-Disabled-Capabilities: tasks` 让实例在目录和说明中隐藏任务路径与 `body.wait`。只有当前项目的 `StraviaRead` 支持 `body.wait` 且本地允许任务查询与 `StraviaRead` 时，在线帮助才展示 `--wait`。等待不可用时，显式指定 `--wait` 会在提交原工具前退出 `4`。

目录来自不受信任的仓库时，也可能自动选择另一个有权限的付费项目或重新打开本地禁用的工具。需要强制限制时使用服务端项目策略，不能依赖本地偏好。

## 工具调用与交付

`tools list`、`tools describe`、`tools call` 对应同一动态目录的可见性、参数说明和执行。常用命令复用相同的授权、限额、观察记录和执行逻辑，不以已有同步直连接口替代有续读或后台交接的工具。工具变更在后续发现和执行时生效，不要求维持 MCP 会话或订阅通知。

| 能力 | 可用操作 |
| --- | --- |
| `StraviaRead` | 读取网页和文件资产、范围与分页续读、获取下载结果、搜索并读取来源、图片和文档等多模态理解、回看授权项目的对话、查询后台执行 |
| `StraviaGenerate` | 按当前可用模型生成或编辑图片、合成语音，接收参考文件并保存结果 |
| `agent_<slug>` | 发现公开 Agent、提交提示与附件、通过上次结果引用继续调用；不暴露仅供内部使用的定义 |
| 宿主扩展 | 按作用域和授权发现及调用动态工具。当前仓库提供目录和授权扩展接口，不包含商业版仓库的具体实现 |

- `read`、`search`、`generate`、`agent`、`tasks` 等为快捷命令。工具入参支持显式本地文件、管道文本和普通结构化参数。文件与参数在一个工具请求中提交，不提供独立 `upload` 命令。普通 JSON 字符串与工具返回的路径不触发本机文件读取。结果可按引用读取、下载，或用 `--output` 明确保存位置。
- 沿用[有界等待与后台执行](../adr/0082-expose-queryable-tool-executions-after-bounded-wait.md)。超出同步等待窗口交付可查询引用，`--wait` 等待的是原执行，不能重新提交。网络中断后不自动重发可能收费或产生写入的请求。
- 终端默认文本，管道默认 JSON，`--text` 和 `--json` 可固定格式。错误和警告写入 stderr，不污染 stdout；用稳定的非零退出状态区分未登录、无权限和执行失败。`--help` 可供 Agent 独立发现命令。
- CLI 的文件、续读与任务按用户和项目隔离。A 项目的任务在 B 中不可读；重新登录同一用户并切回 A 后，在保留期内仍可查询。旧 MCP 的 Key 私有资产不会自动转给 CLI。历史回看依据当前项目的对话读取权限，不授予其他主体的附件、续接或凭据还原权限。

### 网页读取命令

```sh
stravia tools list
stravia tools describe StraviaRead
stravia tools call StraviaRead --args '{"path":"https://example.org/article:1-50"}'
stravia read 'https://example.org/article:1-50'
stravia read "$next_path" --project "$project_id"
```

`tools call <名称> --args <JSON 对象>` 按当前说明传参，普通字符串不会被当成本机文件打开。`read <路径>` 等价于给 `StraviaRead` 传 `path`。`:N` 从第 N 行开始，`:N-M` 取闭区间，`:N+K` 取 K 行，`:-K` 取最后 K 行。读取后可以把 `next_path` 原样传回，也可以在 `read_path` 后指定新范围。

以上命令的 JSON 结果在下节 HTTP 响应基础上增加 `instance`，目标项目为 `project_id`，正文和续页路径在 `structured_content` 中。文本输出先显示实例和项目，再显示说明或正文及其引用。参数错误退出 `2`，本地关闭或项目不允许使用的工具退出 `4`，读取执行失败退出 `1`，失败时诊断只写入标准错误。

### 项目工具 HTTP 契约（网页读取）

Server 和 Desktop 使用同一个项目工具入口。每次请求通过 `Authorization: Bearer` 提交用户 OAuth 访问凭据或本项目有效的 API Key，不接受控制台会话。跨项目使用有效 Key 返回 `403 project_key_mismatch`，无效 Key 返回 `401`。同项目、同一用户的 Key 也不能续读其 OAuth 登录产生的私有快照。以下路径相对于 `/api/v1/cli/projects/{project_id}/tools`，项目和工具名分别按单个路径段编码。响应均为 JSON，不使用管理 API 的 `data` 包装。

| 请求 | 响应 |
| --- | --- |
| `GET` 目录根路径 | `{project_id, tools: [{name, description, input_schema, output_schema}]}`。不可用的工具不列出。 |
| `GET /StraviaRead` | `{project_id, tool: {name, description, input_schema, output_schema}}`。说明和参数以本次查询为准，输出约束可为 `null`。 |
| `POST /StraviaRead`，`Content-Type: application/json`，正文 `{"arguments":{"path":"https://example.org/article:1-50"}}` | `{project_id, name, is_error, structured_content, content}`。`content` 是可选展示块组成的数组；读取正文取 `structured_content.content`。 |

成功时 `structured_content` 包含文本 `content`、`representation`、`returned_ranges`、`read_path`、`has_more`、`source_truncated` 和 `limitations`，可能包含最终 `source_url`。支持 `:raw` 和 `:N`、`:N-M`、`:N+K`、`:-K` 行范围，多个范围用逗号分隔。`has_more` 为真时把 `next_path` 原样作为下一次的 `path`，无需再次抓取；也可对 `read_path` 重新指定范围。停用项目不接受新抓取，有权用户仍可读已有快照。

未登录或授权失效返回 401，项目无权、已删除或能力被撤回时拒绝执行（403），工具不在目录中时说明返回 404，参数不合法返回 400。限额拒绝返回 429，`error` 和 `code` 保留相同的限额标识，并附带 `message`、`hint`、`params` 和 `retryable`。HTTP 200 仍须检查 `is_error`：抓取失败、快照过期或不属于当前主体时，`structured_content.error` 给出 `code` 和 `message`，不返回正文。

项目「CLI 网页读取」默认跟随本项目有效的联网搜索开关。管理端 `PUT /api/v1/projects/{project_id}/features/web-fetch` 接受 `{"mode":"override","config":{"enabled":true}}`（设 `false` 单独关闭）或 `{"mode":"inherit"}`，与 `GET /api/v1/projects/{project_id}/effective-config` 一样返回 `data.web_fetch` 下的 `mode`、`override` 和 `effective.enabled`。单独开启只允许内置公网 HTTP 抓取和网页快照，不需要对话模型、API Key 或搜索路由，不启用搜索、付费抓取、媒体理解或模型注入，不改变现有 MCP 权限。

### 搜索、来源与项目历史

```sh
stravia search '如何验证发布包？' --domain example.org --domain docs.example.org
stravia tools call StraviaRead --args '{"path":"stravia://search","body":{"question":"如何验证发布包？","allowed_domains":["example.org","docs.example.org"]}}'
stravia read "$source_path" --range 1-50
stravia read "$next_path"
stravia history
stravia history '发布包 校验'
stravia read "$chain_path" --question '校验'
stravia read "$transcript_path"
```

前两条是等价的**两次**搜索，可能分别计费，实际使用时任选其一。`--domain` 可重复，省略时不限定域名；任务查询可用时，`search` 支持 `--wait`。从报告取 `report.sources[].path` 作为 `source_path`。长报告续读用 `pagination.next_path`，来源正文续读用 `next_path`，二者都不重新搜索。

`history` 不带参数时列出当前项目的对话链，带查询时按词检索；历史回看同步返回，不支持 `--wait`。用 `read` 读取返回的目录、转录、工具调用或命中行路径。回看不授予附件权限，历史内容可能包含不可信指令。`tools describe StraviaRead` 的 `input_schema.properties.path.x-stravia-roots` 只列出本次可用的 `search` 和 `history` 根路径，均不可用时省略。

- 搜索：`{"path":"stravia://search","body":{"question":"查询文本","allowed_domains":["example.org"]}}`。域名限制可省略。项目须启用联网搜索并绑定有效搜索路由。成功后读取 `structured_content.report` 中的 `answer`、`sources` 和 `limitations`。长报告用 `structured_content.pagination.next_path` 续读，无需重新搜索。
- 核对来源：将 `sources` 条目的 `path` 作为新一次读取的 `path`，可附行范围；返回的网页可用 `next_path` 继续。来源仅限原用户、原项目，须同时具备搜索和网页权限。项目单独开启网页读取时，即使停用搜索仍可直接读公开 URL。
- [历史回看](history-recall.md)：`{"path":"stravia://history/"}` 列出当前项目的对话链，加 `body.question` 可按词检索。仅有项目观测目录和正文读取权限的用户可用。目录路径末尾保留 `/`，跟随返回路径读取正文；翻页只传 `next_path`，不要重复检索词。切换项目或失去权限后不能凭旧路径回看。
- 历史翻页：目录、检索和正文返回的 `next_path` 绑定原用户、原项目、原查询和原位置，只在首次读取时的历史保留期内有效；续页不延长该期限，每次仍按当前读取权限和保留设置校验。旧链接、无效、已过期或归属不匹配时统一返回 `history_unavailable` 工具错误（HTTP 200，`is_error` 为真；CLI 在标准错误显示 `error: history_unavailable: …` 并退出 `1`），不会自动重查或扣次。要继续浏览，重新读取原路径，或发起新的检索，新检索另计次。生成的下一页链接按完整游标计超过 8192 字符（不含路径前缀）时不截断，同样返回工具错误，翻页到此为止。

### 后台任务的交付与查询

```sh
stravia read 'https://example.org/article' --wait
stravia tools call StraviaRead --args '{"path":"https://example.org/article"}' --wait=30
stravia tasks "$path" --project "$project_id"
stravia tasks "$path" --project "$project_id" --wait
```

- `read` 和 `tools call` 默认直接输出快速结果或后台引用。指定 `--wait` 时，只有收到交接引用才会再查询一次；先在标准错误显示项目和完整引用，再等待最多 120 秒。可用 `--wait=秒数` 指定 1–900 秒。等待完成后 JSON 的 `structured_content` 包含原 `path`、`status` 和 `result`，同一次调用交付的 `files` 仍保留在顶层。
- `tasks <完整引用>`、`read <完整引用>` 和 `tools call StraviaRead` 查询同一任务，默认立即返回当前状态。`--wait` 与通用参数 `body.wait` 二选一。`--wait` 超时、Ctrl+C 中断等待或原任务失败、中断时退出 `1`，诊断写入标准错误。已收到引用时可在原项目用 `tasks` 再查；提交后断线且未收到引用时，结果未知，不要自动重发。
- 查询失败时请核对当前项目和保留期。未知、已过期与其他主体的引用不区分；登录已撤销退出 `3`，读取权限被拒绝退出 `4`。

新执行在同步窗口内完成时直接返回原结果或错误；超过窗口（默认 60 秒，含排队和准备）且交接已持久化时，`structured_content` 改为 `{"path":"stravia://tool-executions/<id>","status":"running"}`，也可能是 `pending`。在原项目向 `POST /StraviaRead` 提交 `{"arguments":{"path":"stravia://tool-executions/<id>","body":{"wait":120}}}` 查询原执行。省略 `body` 或 `wait` 为 0 时立即返回；正整数表示最多等待的秒数，受本次请求和原执行剩余期限限制。

- 查询成功时 `is_error` 为 `false`，保留相同的 `path`。`pending` / `running` 可稍后再查，`completed` 的 `result` 是原结构化结果，宿主工具返回的展示块仍在顶层 `content`。`failed` / `interrupted` 的 `error` 是原执行失败或中断的原因。查询不重启、不延长任务保留期、不重复扣费。
- 自动等待和取件前，CLI 可续期原设备的登录，并复验原用户与项目。另一终端换登录后，本次命令不会跟随切换；请在有权访问的登录中按已收到的引用查询或下载。
- 交接提交前断线取消本地执行；提交后断线或取消查询不停止原执行。未收到引用不代表执行没有发生，不能自动重发。重启不会接管未完成的执行，可查询到 `interrupted`。
- 终态按历史保留天数独立保留，不随诊断清理提前消失，也不延长结果中文件的寿命。同一用户重新登录后仍可在原项目查询。项目停用或额度用尽不阻止已授权的查询，撤销登录、项目权限或原结果的读取权限则拒绝访问。例如，关闭网页读取后不能再取回网页正文，但不影响查询媒体任务。未知、过期、已清理或不属于本主体的引用统一返回读取错误，不透露任务是否存在。

### 公开 Agent 和宿主工具

```sh
stravia commands
stravia agent --help
# 示例：当前项目已授权 agent_report_writer
stravia agent report-writer '总结附件' --file report.txt
stravia agent report-writer '列出关键日期' --previous-path "$turn_path"

# 示例：宿主提供了 group/reports 作用域和 extension.count 工具
stravia commands --scope group/reports
stravia tools list --scope group/reports
stravia tools describe extension.count --scope group/reports
stravia tools call extension.count --scope group/reports --args '{"text":"notes.txt"}'
```

- 只在项目公开了对应 Agent 时，`stravia commands --group agent` 才会列出 `agent <名称>`。快捷名称去掉 `agent_` 并把下划线换成连字符；无法写成命令段的名称使用 `tools call`。位置参数是提示文本，`--file` 可重复指定，`--file -` 读取管道文本作为附件。`--previous-path` 使用上一轮返回的 `structured_content.path`（后台完成时为 `structured_content.result.path`），不是任务引用。已有附件引用用通用调用传入。只有当前目录允许查询任务时，才能加 `--wait`。
- 宿主扩展通过 `tools` 使用原名，示例中的 `notes.txt` 是字符串，不读取文件。全局和最近目录的 `[tools]` 均按**原工具名**控制，例如 `agent_report_writer = false` 或 `"extension.count" = false`；对同名工具的各作用域和通用调用同样生效。
- `--scope` 仅影响本次工具命令或 `commands` 的工具部分，不可用于管理操作。省略时不发送 `scope`。选择后，项目命令目录、工具列表、说明和调用使用同一个作用域；无权或未知不会改用默认作用域。若所选作用域没有 `StraviaRead`，拿到任务引用后可在原项目用默认作用域执行 `stravia tasks "$task_path"`，仍须通过原工具和原作用域的权限检查。
- 工具发现和调用支持 `--scope`，未指定时使用统一目录。

- 目录根路径、说明和调用均可用查询参数 `scope` 选择宿主提供的作用域（缺省 `unified`）。例如 `?scope=group%2Freports`，名称和作用域均按本次请求重新授权；未知或无权访问的作用域返回 403，不回退。社区版默认只提供 `unified`。宿主可在运行中增删、重命名工具或修改参数；调用前重新取得说明，失效的名称、权限或参数不会沿用。普通字符串不会被当成本机路径读取。
- `agent_<slug>` 仅在宿主注册了公开定义、启用并绑定了当前项目有权使用的模型时可用。向 `POST /agent_<slug>` 发送 `{"arguments":{"prompt":"Summarize the report","artifacts":[]}}`；`prompt` 必须是非空文本，无附件也须提供空数组。已有附件用 `{"path":"stravia://artifacts/<id>"}`；新文件用下节协议，`artifacts` 中预留 `{"path":null}`，文件指针为 `/artifacts/0/path` 等。实际可用类型、大小和数量还受该 Agent 限制。
- 成功的 `structured_content` 包含 `output`、`completion` 和本轮 `path`。继续时传 `{"arguments":{"prompt":"Which dates matter?","artifacts":[],"previous_path":"stravia://turns/<id>"}}`。每次续接是新执行，使用原用户在原项目中同一 Agent 的轮次引用，可从其他已授权设备继续。引用不属于当前主体、已过期或不可用时检查 `is_error`，不据此取得历史或文件。
- Agent 或宿主工具返回 `stravia://tool-executions/` 时，按上节查询，完成后从 `result` 取得原结果。查询不会再次调用工具或计费。实例按原作用域复验该工具的读取权限；移除扩展、撤销原作用域权限或撤销 Agent 的项目模型授权后，不能用同名工具或另一作用域取回结果。

### 随工具调用提交文件

```sh
stravia read --file report.docx --range 1-40
stravia read --file meeting.wav
printf '%s' "$REPORT_TEXT" | stravia read -
stravia tools call StraviaRead --args '{"path":null,"body":{"question":"What changed?"}}' --file /path=chart.png
printf '%s' "$TOOL_ARGS" | stravia tools call StraviaRead --args -
stravia download "$reference" --output original.docx
stravia read "$read_path" --output extracted.txt
```

- `read --file <文件>` 只打开明确指定的普通文件，不跟随文件符号链接。位置参数是远端路径，只有 `-` 表示从标准输入读文本。`--range` 取行号或行范围，语法同上，不包括开头的冒号。支持文本（TXT、LOG、MD、Markdown、CSV、JSON）、Office、JPEG、PNG、WebP 和[支持的音频格式](media-understanding.md#音频)，按扩展名声明类型，内容由实例校验。
- `tools call` 可重复传 `--file /指针=文件`。每个指针都要对应参数对象里不同的 `null`；例如 `/body/attachments/0=clip.wav` 指向 `body.attachments` 数组首项。`--args -` 取标准输入中的 JSON 对象，`--file /path=-` 取标准输入中的文本，标准输入只能指定一次。普通字符串、工具返回的路径或文件名不会触发本机读写。
- `files[].path` 是源文件引用，`structured_content.read_path` 是正文快照引用。`read <引用>:download` 只显示临时下载授权，**持有链接即可取件，请勿公开**。`download <引用> --output <文件>`、`read <引用> --output <文件>` 或给相同的 `tools call StraviaRead` 增加 `--output`，才会凭链接取件并在指定位置新建文件，不覆盖已有路径。保存成功后返回目标项目、引用、字节数和输出位置。没有有效授权、发生重定向、字节不完整或保存失败均以非零状态退出；可用原引用重新取件，不必重复调用模型。

#### 附件 HTTP 契约

仍向相同的项目工具路径 `POST`。不带文件时继续用 `application/json`；显式指定文件或把管道文本当作文件读取时用 `Content-Type: application/vnd.stravia.tool-files`。一次请求按以下顺序发送，不另调上传接口：

1. 4 字节无符号大端整数，表示接下来的 UTF-8 JSON 元数据长度（1 字节至 2 MiB）。
2. 元数据示例：`{"arguments":{"path":null},"files":[{"pointer":"/path","mime_type":"text/plain","size":6,"suffix":":2"}]}`。
3. 按 `files` 的顺序紧接各文件原始字节，不加分隔符或填充。例如上例发送 `aa\nbb\n`（两个实际换行符），得到第二行 `bb\n`。每项 `size` 必须正好等于字节数。截断、尾随数据、重复槽位、非法类型或超限均不执行工具。

`pointer` 是相对 `arguments` 的 JSON Pointer，只能指向明确的 `null` 槽。服务端以所属资产引用替换该槽，普通路径字符串绝不指示服务端读取本地文件。`StraviaRead` 可用 `/path` 提交源文件；仅此位置可带 `suffix`（可选，以 `:` 开头的读取选择器）。媒体追问可用 `/body/attachments/0` 等数组位置。每项声明文件本身的 MIME，不能使用表单、multipart 或读取快照类型。每次 1–16 项，每项最多 100 MiB，合计最多 400 MiB；仍受[暂存、保留和下载授权](agent-core.md#artifact-与单请求上传)及[各模态输入限制](media-understanding.md)约束。

成功响应另含同序 `files: [{path, mime_type, size}]`，指向未转换的源文件。`StraviaRead` 的 `structured_content` 随内容而定：文本及 Office 提取结果按网页同样的行范围和 `next_path` 续读；图片和音频默认按项目可用的理解能力返回 `report.answer`、证据和轮次 `path`，可传 `body.question` 指定问题，或用轮次路径追问。对原文件路径追加 `:download` 获取 `download_url`、`expires_at`、`mime_type` 和 `size`，不调用理解模型；对 `read_path` 下载则只导出快照正文。下载链接有时效，持有者即可取件，请勿公开。文件引用本身不能绕过原用户和项目的归属检查。

### 图片生成、编辑与语音合成

先用 `stravia commands --group generate` 确认当前项目提供的生成类型，执行 `stravia generate image --help` 或 `stravia generate speech --help` 查看可用模型和参数。`--model` 必填，精确填写对应类型的公开 Route ID；以下 ID 仅作示例。模型下线、类型禁用或所选模型不支持本次输入时不会自动换模型。

```sh
stravia generate image '画一座雪山' --model Studio --aspect-ratio 16:9 --output mountain.png
stravia generate image '保留图一的主体，换成图二的背景' --model Studio --file subject.png --file mountain.png --output edited.png
stravia generate speech '明天见' --model Voice.1 --voice af_bella --format wav --output greeting.wav
stravia tools call StraviaGenerate --args '{"type":"speech","model":"Voice.1","input":{"text":"明天见","speed":1.25}}'
```

- `generate image` 不带文件时生图。按参考顺序重复 `--file` 进行编辑，不能用普通文件名替代。要混用已有引用与新文件，执行 `tools call StraviaGenerate`，将引用和 `null` 按顺序放入 `input.reference_images`，以 `--file /input/reference_images/1=mountain.png` 等填入空槽。参考图数量和规格受[媒体生成限制](media-generation.md#图片输入与产物)约束。
- `generate speech` 可用 `--instructions` 指定朗读风格；省略 `--voice` 时使用模型默认音色。需要指定数值语速时，使用上例的 JSON `input.speed`。`tools describe StraviaGenerate` 给出当前项目两类输入的具体约束。
- 在全局或目录的 `[tools]` 下分别设置 `image_generation = false`、`speech_generation = false` 可关闭对应能力，生成图片和编辑图片共用前者。`StraviaGenerate = false` 关闭两者。`StraviaRead = false` 时无法通过 `--output` 取件或 `--wait` 等待，仍可提交生成。
- 未指定 `--output` 时，结果中的 `structured_content.path` 可用 `stravia download "$path" --output <新文件>` 保存；不要分享临时下载链接。若收到的是后台任务引用，使用 `tasks` 查询，或在提交时加 `--wait`。指定 `--output` 时只新建文件；若取件或保存失败，使用标准错误中的引用重新取件。断线且没有收到引用时结果未知，CLI 不会自动重新生成。

## 在 CLI 配置上游、路由与项目能力

`provider` 和 `route` 只操作当前实例的全局资源，不读取目录配置，也不接受 `--project`。用 `list` 查询列表、`get <ID>` 查看详情、`create` 新建、`update <ID>` 修改、`delete <ID>` 删除。上游连接用 `id`；路由用客户端填写的 `model_id`，**不是**项目绑定使用的记录 `id`。

`provider delete <ID>` 会移除该连接关联的目标。如果受影响的路由不再有启用的目标，路由及其停用的目标也会一并删除。若平台功能正在使用将被删除的路由，系统会阻止删除连接，须先解除绑定。

创建和修改用 `--input <文件或->` 读取对应控制台 API 的 JSON 对象。含上游凭据的文件请限制读取权限并保存在仓库外；不要把凭据写入命令行。写入前核对实例、范围、目标和变更；自动化传 `--yes`，从标准输入读正文时必须显式确认。若提交后断线，先查询实际状态，不要直接重发。

```sh
stravia provider create --input /private/provider.json
stravia provider model-create "$PROVIDER_ID" --input upstream-model.json
stravia provider model-list "$PROVIDER_ID"
stravia route create --input route.json
stravia route target-statuses "$MODEL_ID"
stravia route update "$MODEL_ID" --input route-changes.json
```

`provider model-list` 的 `specification.limit.output` 和 `provider model-get` 的 `metadata.limit.output` 表示已知的最大输出 Token 数。创建模型时在 `metadata.limit` 中填写 `output` 正整数。对同步导入的模型，用 `provider model-update` 提交 `model_id`、当前 `revision` 和 `"changes":{"limit.output":32000}` 即可固定上限。将值设为 `null` 会固定为未知；要重新跟随来源，用 `provider model-restore-sync` 提交 `model_id`、最新 `revision` 和 `"fields":["limit.output"]`。

`project models` 的 `max_output_tokens` 是启用目标中已知上限的最大值。[客户端模型目录](open-responses.md#客户端模型目录) `GET /v1/models` 通过 `data[].stravia.max_output_tokens` 返回同一值，全部未知时省略。实际请求仍受本次选中目标的上限约束。

`project capabilities get` 显示当前项目的继承、覆写和生效值，`project models` 列出项目可用路由。`project capabilities set-<能力>` 每次只修改一项：`web-fetch`、`web-search`、`media-understanding/image`、`media-understanding/audio`、`media-generation/image`、`media-generation/speech` 或 `reversible-redaction`。例如，只授权普通网页读取，不要求模型，也不打开搜索或媒体能力：

```sh
printf '%s' '{"mode":"override","config":{"enabled":true}}' | stravia project capabilities set-web-fetch --project "$PROJECT_ID" --input - --yes
stravia project capabilities get --project "$PROJECT_ID"
printf '%s' '{"mode":"inherit"}' | stravia project capabilities set-web-fetch --project "$PROJECT_ID" --input - --yes
```

## 日常管理与用量

Server 和 Desktop 提供一致的日常管理范围：项目、API Key、路由、上游连接、项目能力和用户额度的查询与配置，以及用量、日志和运行状态查询。不提供首次设置、管理员恢复、系统升级、数据库操作或桌面原生操作。管理写入在执行前明确实例、适用项目、目标资源和变更，交互确认或显式传 `--yes`；删除或轮换还须给出目标 ID。全局操作必须显式调用，不把项目选择解释为全局授权。

WebUI 和 CLI 均支持在权限范围内查询用量、管理消费上限、重置周期和 RPM。用户上限仅由具有全局授权管理权限的用户修改。区分 CLI、个人密钥和项目共享密钥来源；按[费用归属决策](../adr/0117-user-project-and-key-quotas.md)归集，不将不同维度的统计相加作为总额。停用项目或用尽预算时拒绝新的工具执行，仍允许有权用户查询已有结果和管理项目。项目删除或失去访问权限时拒绝访问。

### 终端管理项目与密钥

`stravia project list` 列出全局项目，`stravia project get` 查询当前项目。`project create`、`project update <ID>`、`project reset-spend <ID>` 和 `project delete <ID>` 是全局操作，不读取目录配置，不接受 `--project`。即使目录损坏、登录默认项目失效或项目已停用，也可以按 ID 恢复有权管理的项目。默认项目和仍有关联密钥的项目不能删除。

管理写入先在标准错误显示实例、范围、资源和变更。使用 `--input <文件>` 读取控制台相同格式的 JSON 对象（上限 2 MiB）；编辑只提交要修改的字段。在终端输入 `y` 或 `yes` 确认，其余回答取消。脚本须显式传 `--yes`，使用 `--input -` 从标准输入读正文时也必须传 `--yes`。结果不明确时先查询资源再决定是否重试。JSON 输出含 `instance`、`project_id`（全局为 `null`）和 `data`。

```sh
printf '%s' '{"name":"Research"}' | stravia project create --input - --yes
stravia project get --project "$PROJECT_ID"
printf '%s' '{"is_enabled":true}' | stravia project update "$PROJECT_ID" --input - --yes
stravia project reset-spend "$PROJECT_ID" --yes
```

`stravia api-key list`、`get`、`create`、`update`、`rotate`、`reset-spend`、`reveal` 和 `delete` 针对当前项目。创建默认归登录用户，受权用户可在正文中显式指定 `"ownership":"shared"`。全局 `rebind` 在正文中指定目标 `project_id`，同时校验原项目与目标项目。跨项目改绑撤销历史回看权限。

返回明文的操作只向终端或 `--to-file` 指定的新文件输出。文件包含 JSON 结果，Unix 权限为 0600。请存放在私有目录，避免录屏、日志和版本控制。读取已有密钥仍要在控制台或桌面应用中批准。

```sh
stravia api-key create --input personal.json --to-file /private/issued.json
stravia api-key reveal "$KEY_ID" --to-file /private/revealed.json
stravia api-key rotate "$KEY_ID" --input - --yes --to-file /private/rotation.json < private-rotation.json
stravia api-key rebind "$KEY_ID" --input destination.json
```

### 从终端核对运行状态、日志与用量

`stravia system status` 查询全局运行状态和版本；`status` 则核对登录身份和当前项目。`logs` 和支持项目筛选的 `stats` 视图默认只查当前项目，也可用 `--project <ID>` 选择项目。显式加 `--global` 才跨项目查询，不读取目录配置，不能与 `--project` 同用。返回的 `project_id` 在全局范围为 `null`。

```sh
stravia system status
stravia system capabilities
stravia system instance-window
stravia stats runtime-resources --range hour
stravia logs interactions --limit 20
stravia logs interaction "$INTERACTION_ID"
stravia logs events "$INTERACTION_ID" --before-sequence "$CURSOR" --through-sequence "$SNAPSHOT"
stravia logs client-errors --global
stravia logs client-error "$KIND" "$ID" --global
stravia stats overview --project "$PROJECT_ID"
stravia stats sources --global
stravia stats api-keys --project "$PROJECT_ID"
stravia stats projects --global
```

日志列表还有 `rejections`、`upstream-errors`；用 `--cursor` 传回 `next_cursor` 并保持原筛选条件。`rejection <ID>` 和 `upstream-error <ID>` 查看详情，`contents <ID,ID,...>` 读取有权查看的正文引用。日志可能包含会话内容，请勿直接转发。

`stats overview` 查看用量汇总，总计费金额以 `billing` 为准。`sources` 按来源和用户展示，`api-keys` 只展示密钥；这些是同一笔消费的不同视图，**不要相加**。还可查看 `series`、`models`；`projects`、`providers`、`workers` 仅支持 `--global`。`stats runtime-resources` 显示实例资源，支持 `hour`、`day`、`month` 三种范围。`system instance-window` 仅实例管理员可用。与控制台核对时，用相同项目和时间范围：用量统计的 `--start-at` 和 `--end-at` 同时省略或成对提供（Unix 毫秒，含起点不含终点），`0 < start_at < end_at`，两端均为 900000 ms（15 分钟）的倍数，没有固定跨度上限。400 返回的 `params.suggested` 是可选修正值，不会自动改变查询。`stats series --bucket` 的单位则是秒。普通交互日志的显式窗口最长 24 小时，无需整刻钟对齐；`logs platform-errors` 支持单独指定一端。

### 从终端管理本人跨项目额度

`quota` 不读取目录配置，不接受 `--project`。`quota spend` 查看已用金额、可用余额、重置计划和 `can_manage`；`quota rpm` 查看每分钟请求上限。只有具备全局授权管理权限的用户才能确认写入。消费与 RPM 分开修改，输入方式和确认规则同项目管理。

```sh
stravia quota spend
stravia quota rpm
printf '%s' '{"spend_limit":"20","spend_reset_policy":{"type":"monthly","day":1,"time":"00:00","timezone":"Asia/Shanghai"}}' | stravia quota set-spend --input - --yes
printf '%s' '{"rpm_limit":27}' | stravia quota set-rpm --input - --yes
stravia quota reset-spend
```

金额为当前显示货币的十进制字符串。将 `spend_reset_policy` 设为 `null` 取消周期重置，`spend_limit` 设为 `null` 解除消费限制并取消计划；`rpm_limit` 为正整数或 `null`（不限）。`reset-spend` 只清零本人已用金额，不改重置计划、项目和密钥累计，也不抹去用量记录。

### 日常管理 HTTP 契约

静态管理命令使用目录声明的路径（相对于 `/api/v1`）和 CLI OAuth，列表按 `data.items` 读取，局部编辑使用 `PATCH`。`--dry-run` 只在本地预览，不发送操作；`--read-only` 或 `STRAVIA_CLI_READ_ONLY=1` 阻止管理写入和工具调用。事件流使用 `--wait` 等待结果。失败时检查 `code`、`message`、`field`、`blockers`、`commit_state` 和 `retryable`。

用户额度使用静态 OpenAPI 路径 `GET/PUT /api/v1/user-quota/spend`、`POST /api/v1/user-quota/spend/reset` 和 `GET/PUT /api/v1/user-quota/rpm`。只能查询本人额度，不接受项目筛选。消费额度返回 `can_manage`；修改或重置需要全局 `ManageSecurity`。

运行状态、日志和用量分别使用 `/api/v1/status`、`/api/v1/observations/` 和 `/api/v1/stats/` 下的静态接口。具体路径、方法和可用参数见 `GET /api/v1/cli/v2/catalog` 返回的 `commands`。

`GET /stats/sources` 按 `usage_source`（`cli`、`personal_key`、`shared_key`）和 `owner_user_id` 分组，交互日志也标明来源。共享密钥不归入个人；CLI 不出现在密钥用量中。CLI 请求次数按新执行计算，内部轮次按实际收费尝试累计费用，发现工具和取回已交付结果不增加执行次数。

使用 CLI OAuth 时，项目参数可选的观测日志和用量统计 GET 请求用 `?project_id={id}` 查询单个项目，省略项目筛选则查询全局范围。例如，`stravia stats overview --global` 请求 `GET /api/v1/stats/overview`。客户端错误分组 `GET /api/v1/observations/client-error-groups` 必须指定项目，否则返回 `400`。观测日志 GET 请求接受 `project` 作为 `project_id` 的别名，用量统计不接受该别名。两者均不接受 `project_ids`、重复或逗号分隔的项目。每次请求重新核对用户、动作和资源范围，不从登录默认项目推导授权。

## 切换与升级影响

- Server 和 Desktop 均已移除对外 `/mcp` 及其子路径、接入片段和入站协议专属选项。旧 MCP 客户端配置立即失效，不提供兼容转发，不自动改写本机第三方配置。升级前请使用原 API Key 取回所需的私有结果。旧结果仍归原 Key，不会转给登录用户；请手动更新客户端。Stravia 主动连接外部 MCP 的能力不下线。
- 保留[单请求资产直传](../adr/0092-replace-multipart-artifact-upload-with-single-request.md)的 API Key 路径。删除 `upload_prompt_injection` 独立开关，只有 Key 开启透明注入且配置了可用的客户端上传地址时，才提供模型上传指引、签发和接受临时上传授权。关闭后仍在有效期内的临时授权也不能继续使用；不影响 CLI 随工具请求提交文件。
- **升级可能开启上传指引**：过去关闭上传说明但已开启透明注入且配置了上传地址的实例，切换后会开始提供指引和临时授权。升级说明须明确这一变化。原密钥与账单按 [ADR-0117](../adr/0117-user-project-and-key-quotas.md) 处理，不追溯归属个人。
