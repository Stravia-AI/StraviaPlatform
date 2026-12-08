# 专属 Vendor 插件抓包与官方 CLI 版本对齐

本文件为 [`SKILL.md`](../SKILL.md) 的按需流程参考。对齐官方 CLI 新版本、隔离抓包（TLS ClientHello / HTTP / WebSocket）、更新 `egress-shape*.json` 或捕获夹具，以及排查上游门控与协议漂移时，严格按第 1–3 步执行，完成后回到主文件第 5 节执行统一构建、验证与清理。宿主网络与 Egress Shape 的设计边界见 `docs/design/vendor-plugins.md`。

## 1. 建立仓库基线与上游差异

先从仓库 live 文件确立现状，不凭记忆或旧文档假设版本：

- 读取目标插件 crate（`backend/crates/stravia-vendor-<crate>/src/`、`egress-shape*.json` 与 `tests/`）、对应 `backend/crates/stravia-core/src/plugin/network/shape/fixtures/*`、宿主验收测试与 `docs/research/` 文档，列出当前对齐版本、UA、端点、头序、传输封装、请求体白名单、shape 名称及 `revision`（若引用内置通用 shape，同时核对 `stravia-core/src/plugin/network/shape/data/`）。
- **锁定官方最新主线目标版本**：先从官方默认面向用户的发布入口确立唯一目标版本（官方默认安装脚本、官网 changelog / latest 端点或主包 registry），核验版本与发布日期，不以滞后的开源镜像或仍在维护的旧渠道（如 legacy `stable` / v1）替代最新主线（如 `unified` / v2）。若最新主线相对现有插件发生架构或协议断代、改动明显超出当前范围，须在完成最新主线实抓取证后向用户呈报差异与取舍，不得静默降级到旧渠道版本。
- 核对目标版本变更：
  - **开源客户端**：对比当前对齐 tag 至目标版本源码 diff，重点检查版本常量、UA 组合、模型发现与版本门控、HTTP／WS 头序与 beta 标志、请求体白名单、工具声明与会话元数据；若开源仓库滞后于最新发行包，仅作辅证，线缆行为以最新发行包实抓为准。
  - **闭源／混合二进制**：按官方默认安装入口获取并校验目标最新版产物，结合反汇编／解包／符号／protobuf 描述符定位常量、枚举、UA 与传输路径；下载包与 updater manifest 来源 URL 不同时分别校验，不凭版本号或共享 commit hash 推定与旧渠道字节或协议一致。
- 组合字段（如 UA 中的 SDK／runtime／CL 版本、内部枚举值、实验开关）一律以目标最新版源码或真实二进制抓取为准，逐项核实后再动代码。

完成条件：已记录目标最新主线版本的权威来源（URL、版本号、发布日期），每项协议、门控与模型差异均映射到具体源码位置、二进制证据或待抓包验证点；区分实证事实、单变量推论与未证实项。

## 2. 隔离抓包与最小上游验证

在独立临时目录 `/tmp/<vendor>-align-<ver>/` 内执行**第 1 步锁定的官方最新主线入口产物**（按默认运行形态启动，包括其内置 runtime／agent-host／子进程），使用隔离的 `HOME`／`XDG_*`／`APPDATA`、空配置与空工作区、进程级临时 CA；关闭分享并限制工具权限为只读或 `ask`，避免污染宿主环境或触发真实工具执行。禁止因旧渠道产物更接近现有插件或更易驱动，而改抓旧渠道二进制并用静态字符串／commit hash 推断最新版线缆行为。

- **仅需离线观测 ClientHello 与请求头序**：优先使用 `stravia-tools capture-client`（在 loopback 记录同连接 ClientHello 与脱敏 HTTP／WS 原始头，参数见 `--help`）。
- **需过真实上游（如多步 bootstrap、动态元数据或验证 HTTP 200 接受）**：使用本地 loopback TLS MITM 代理捕获同连接原始 ClientHello 字节、HTTP/1.1 或 H2／WS 头序及脱敏请求体；仅对最小代表样本转发官方端点，其余用例本地合成响应终止。
- **覆盖完整传输面**：同一客户端存在多套传输栈或连接模式时（如 HTTP 与 WebSocket、一元 RPC 与流式推理），分别抓取；每条路径至少采集两次独立连接（对应 `*.json` 与 `*.repeat.json`）以识别每连接变化字段（随机扩展序、session ticket、padding、nonce、request-id）。
- **凭据与脱敏边界（硬约束）**：
  - 匿名免费层以最小请求探活并留意公网 IP 限流，不触碰个人账号。
  - 若任务需要借用线上 Stravia OAuth／账号凭据，先确认本次请求已获明确授权；仅以只读方式（SQLite 使用 `file:...?mode=ro`）在内存中提取短期 `access_token`，原库保持只读且不读取、不复制、不轮换 `refresh_token`。
  - 所有抓包产物程序化脱敏后方可进入仓库：`Authorization`、`Host`、动态 `Content-Length`、cookie、account／session／request ID 替换为 `<redacted>`，保留真实头序与静态字面量；所有凭据与真实对话内容不打印、不入库、不写入宿主 HOME。

完成条件：已从第 1 步锁定的最新主线产物（且运行版本与目标版本一致）取得每条受影响传输栈的同连接 ClientHello 与脱敏请求捕获，并完成脱敏校验；原库与宿主环境无未授权改动。

## 3. 对齐插件代码、Egress Shape、夹具与文档

- **插件实现**：按实测与源码证据同步版本常量、UA、端点、头序、帧封装（如 `Content-Length` 与 `Transfer-Encoding: chunked`）、请求体投影、工具分组、元数据标签及模型目录／兼容修复；出站 wire 适配留在协议边界，不污染 canonical 对话历史，不留旧版本特判或兼容垫片。
- **Egress Shape 与 `revision` 规则**（由 `stravia-core` `plugin::network::shape::tests` 强校验）：
  - 逐项比对新旧 ClientHello 的 cipher suites、extensions 及顺序／随机性、supported_groups、key_shares、signature_algorithms、ALPN、padding 与 JA3／JA4。
  - **TLS 或传输身份字节有变化**：必须递增对应 `backend/crates/stravia-vendor-<crate>/egress-shape*.json`（或通用内置 `shape/data/*.json`）的 `revision`，或新增独立 shape，禁止复用已变更连接身份的旧 `revision`。
  - **仅更新采集元数据（`source` provenance）且 TLS 字节完全一致**：保持 `revision` 不变。
- **测试夹具与回归**：
  - 刷新对应 `backend/crates/stravia-core/src/plugin/network/shape/fixtures/*.json` 与 `*.repeat.json`；有对照价值的历史 CLI 请求样本可按版本保留。
  - 同步更新插件单元测试、真实 Wasm 契约测试与宿主 shape 验收测试，断言精准覆盖变更点（头序、帧封装、标签、工具形状与关键回归）。
- **文档**：更新对应 `docs/research/*.md`（写明版本、采集日期、实连与合成样本边界，不把客户端抓包写成上游永久放行承诺）。

完成条件：代码、`egress-shape*.json`、夹具、测试与文档口径一致，每处改动均有第 1–2 步证据对应；随后回到 [`SKILL.md`](../SKILL.md) 第 5 节执行重建、验证、清理 `/tmp/<vendor>-align-*` 与密钥扫描，并在交付中报告版本差异、真实上游验证边界、剩余风险，以及部署时是否需要重新导入重建后的独立 Wasm 插件或重同步模型目录。未经明确授权不执行 `git commit` 或 `git push`。
