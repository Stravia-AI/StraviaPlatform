# 发布带签名的 Desktop 更新

Stravia Desktop 使用 Tauri updater 的独立签名密钥。GitHub Release 仍是更新产物、清单与签名的权威来源；应用更新发现默认通过内置的生产更新分发服务进行，也可用 `STRAVIA_UPDATER_URL` 覆盖，该服务提供 GitHub 兼容的 Release 列表与重写后的清单，`release_url` 仍指向官方 GitHub Release。发布流程要求 Windows x86_64、Windows ARM64、Linux x86_64、Linux ARM64、macOS Intel、macOS Apple Silicon 六个平台的 updater 产物与签名全部存在，才会生成 `stravia-updater.json` 并公开 Release。

Server 压缩包发布 Linux x86_64/ARM64 GNU 和 Windows x86_64/ARM64 版本；不再提供 Linux musl 静态二进制包。容器镜像仍使用 Debian 基础镜像：正式发布任务通过 `.github/docker/release.Dockerfile`（`debian:trixie-slim`）直接打包 `build-linux-x64` 产出的 `linux-x86_64-gnu` 和 `build-linux-arm64-server` 产出的 `linux-aarch64-gnu` 服务端二进制以消除重复编译，根目录 `Dockerfile` 继续保留给源码构建与非发布态跨架构构建校验。

容器 WebUI 依赖安装层必须同时复制 workspace manifests、`bun.lock` 和 `patches/`，再运行锁定安装；补丁变化必须使该层缓存失效。不得因补丁仅用于桌面测试而从容器安装输入或 `patchedDependencies` 中移除它。Rust 编译层还必须保留 `frontend/stravia-webui/src/assets/icons/` 的原始 SVG（供 Vendor Plugins 编译时内嵌品牌图标）和 `frontend/stravia-webui/static/stravia-logo.svg`（供 Gateway 与插件管理器内嵌）；WebUI 的 `dist` 不能替代这些源文件。

## PostgreSQL 18 随包运行时

主版 `release.yml` 通过 `workflow_call` 复用 `pg-sidecar.yml`，使用固定版本与源码 SHA-256 构建六个平台，不依赖历史运行。手动 `workflow_dispatch` 只验证构建，不发布。`.github/actions/stage-pg` 从同一次运行取 `pg18-sidecar-<目标>`，核对归档 SHA-256，将 `runtime/` 暂存为 `pg18/`。Linux 和 macOS 取 `.tar.xz`，Windows 取 `.zip`；目标为 `linux`、`macos` 或 `windows` 加 `-x86_64` 或 `-aarch64`。

- Server 解压后从 `<包名>/bin/stravia-server`（Windows 加 `.exe`）启动，保留相邻的 `<包名>/lib/stravia/pg18/`，不要只复制可执行文件。Windows 需安装对应架构的 Microsoft Visual C++ 运行库。
- 发布镜像直接复用两份 Linux Server 归档，构建上下文为 `linux/{amd64,arm64}/{stravia-server,pg18}`。源码镜像在上下文根放目标平台的 `pg18/`，传 `--build-arg PG_SIDECAR_DIR=pg18`；省略时不内嵌。两者均安装到 `/usr/local/lib/stravia/pg18/`，构建时使用非 root 用户检查工具能否启动。
- Desktop 发布前将目标平台的 `runtime/` 放到 `backend/apps/stravia-desktop/pg18/`。Linux / Windows 由 `tauri.release.conf.json` 把整棵目录放到资源根；macOS 交叉打包在签名前复制到 `Contents/Resources/pg18/`。普通 Cargo 测试和默认 Tauri 构建不依赖暂存目录，也不生成含运行时的安装包。
- POSIX 本地开发使用 `task dev:server` 或 `task dev:desktop`，由 `task prepare:pg-sidecar` 从 `PATH` 校验 PostgreSQL 18 并在 Cargo 目标目录生成启动脚本。Nix Server 包直接引用 `postgresql_18` 闭包。两类脚本均不可替换成软链，也不可跨机器单独分发。

## 独立 CLI 归档与本地验证

[安装和命名规则](design/stravia-cli.md#安装独立客户端)。`cli-release.yml` 从 `cli-vX.Y.Z`（可带预发布后缀）校验 `backend/apps/stravia-cli/Cargo.toml` 的独立版本，在 Linux x64 原生冒烟，单独发布六包和 `SHA256SUMS`。`0.8.4` 已随主版发布，不重复发布。每个归档的根目录 `stravia-cli-v<版本>-<平台>` 包含 `stravia`（Windows 为 `stravia.exe`）和 `LICENSE`。汇总时核对全部六包、可执行权限与机器架构，再纳入 `SHA256SUMS`，不加入 Desktop updater 清单或 Server 容器。

以下是**本地**验证，不推送、不触发流水线、不发布。以 Linux x64 为例，版本取自 CLI crate；使用其他目标时替换 `target`。各目标需要相应的 Rust 标准库和链接工具。Linux 交叉编译沿用工作流的 GNU ARM64 工具链、Windows `cargo xwin build`（含 ARM64 clang 包装）、macOS osxcross 与 `rcodesign`；也可在对应系统原生构建。macOS 原生打包需要 `codesign`。

```sh
task prepare:crates
version=$(python3 -c 'import tomllib; print(tomllib.load(open("backend/apps/stravia-cli/Cargo.toml", "rb"))["package"]["version"])')
target=x86_64-unknown-linux-gnu
cargo build --locked -p stravia-cli --release --target "$target"
python3 .github/scripts/package_cli.py pack --version "$version" --target "$target"
python3 .github/scripts/package_cli.py smoke --version "$version" --target "$target"
```

Windows 两种架构构建 CLI 时单独设置 `RUSTFLAGS="-C target-feature=+crt-static"`（PowerShell：`$env:RUSTFLAGS = '-C target-feature=+crt-static'`）。只在本次 CLI 构建进程中设置，避免影响其他程序。工作流用 `llvm-readobj --coff-imports` 检查不依赖额外安装的 Visual C++ Redistributable。

目标为 `x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-apple-darwin`、`aarch64-apple-darwin`、`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc`。将六个包放入 `target/cli-dist`，执行 `python3 .github/scripts/package_cli.py check --version "$version"`；也可用 `--output-dir` 指定归档目录。`check` 不执行程序，不能替代 `smoke`。

发版前在**各目标的原生系统与架构**上对同一批可信归档执行 `smoke`（Windows 用 `python`，版本和目标替换成实际值）。脚本在空工作目录、隔离 `HOME` / `USERPROFILE`、空 `PATH` 下运行解包程序，检查版本、帮助及未登录时的退出码、标准输出与错误提示，macOS 另验签。Python 仅是维护者的验证工具。该检查不打开浏览器、不登录、不写入真实凭据；实际 OAuth 回跳与凭据权限应在隔离实例另验。工作流只在 Linux x64 原生执行该冒烟，交叉构建、QEMU 或 Wine 不能代替其他平台的原生记录。

## 更新分发服务配置

Server 与 Desktop 内置生产更新分发服务 `https://updater.stravia.cn`，发布包无需额外设置环境变量即可使用。可用进程环境变量 `STRAVIA_UPDATER_URL` 覆盖；Server 的 `--updater-url` 优先于该环境变量。覆盖值必须为公开 HTTPS 基址，可带路径前缀，末尾斜杠会被规范化。两端由 Core 统一选择默认地址，不依赖 CI 注入或运行机器的环境配置。

- 更新检查请求 `<base>/api/v1/releases?per_page=100&page=N`，清单来自服务返回的 `stravia-updater.json` asset URL。客户端最多检查 10 页，超过视为错误。应用不再直接查询 GitHub Releases API，也没有旧入口后备。
- 未配置覆盖值时使用内置生产地址；显式空值、空白或非法地址只在检查时产生 `UPDATE_SOURCE_INVALID`，不会静默回退或阻止 Server/Desktop 启动及其他功能；debug 构建仍默认禁用生产更新检查。
- 更新通道默认由当前安装版本推导（正式版为 `release`，预发布版为 `beta`），管理员可在设置中或通过 `PUT /api/v1/updates/channel` 显式切换并持久化保存，升级后保持已选通道不变。`release` 通道仅发现高于当前版本的稳定版；`beta` 通道发现高于当前版本的测试版与正式版。从 `beta` 切回 `release` 不会自动降级，会清除跨通道缓存与内存中未安装的预发布安装包，并等待下一个高于当前版本的正式版发布后自动回到稳定通道。
- 跳过版本、出站代理偏好、HTTPS 校验和 Tauri 签名校验保持不变。后台任务每 15 分钟轮询一次自动检查：对「已是最新」的成功结果复用 1 小时，缓存中仍有待安装候选版本时复用 30 分钟，检查失败后退避 15 分钟。切换更新通道会立即使旧通道缓存失效。手动检查始终绕过缓存。
- 历史缓存的 manifest 下载入口必须匹配当前生效的更新源，包括未覆盖时的内置生产源。旧 GitHub 地址、其他服务地址或非法覆盖配置下，仍展示历史版本信息但禁用下载并报告错误；不匹配来源的缓存不会阻止自动检查重新发现清单，也不会通过猜测 tag 改写旧地址。
- 服务返回的 `release_notes_url`/`html_url` 必须是官方 GitHub Release URL；清单平台 URL 由服务改写，但签名仍由现有 Tauri 公钥验证。

## 首次生成和托管密钥

在受控的离线工作站生成密钥，不要在 CI runner、共享终端或仓库目录中生成：

```bash
bunx --bun tauri signer generate -- -w /secure/offline/stravia-updater.key
```

将以下值写入 Forgejo Actions 仓库或组织 Secrets：

- `TAURI_SIGNING_PRIVATE_KEY`：私钥文件内容。
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`：私钥密码；发布流程不接受空值。

对应公钥以 Tauri 所需的 base64 编码 Minisign 公钥文本固定在 `backend/apps/stravia-desktop/tauri.conf.json` 的 `plugins.updater.pubkey`，打包与运行时验签共用这一来源，不再从环境变量或 Actions secret 注入。当前公钥取自 [v0.7.0 的已发布 Desktop 程序](https://github.com/Stravia-AI/StraviaPlatform/releases/download/v0.7.0/stravia-desktop-v0.7.0-darwin-aarch64.app.tar.gz)，并已核对同版更新归档的签名；不得用临时生成的密钥替换。

本地 `task build:desktop` 仍使用 release 优化，但默认不生成需要生产私钥的 updater 产物；Linux 可指定 `BUNDLES=deb` 或 `BUNDLES=appimage`，Windows 可使用 `task build:desktop:installer`。通过 Tauri 打包发布时使用 `task build:desktop CONFIG=tauri.release.conf.json`（按平台指定 `BUNDLES`），显式开启更新产物及签名。此命令不适用于下文的 macOS 交叉打包。`.github/scripts/configure_updater_signing.py` 只检查私钥、密码及仓库公钥，不重写源码配置。两种构建的更新安装都强制验签，区别仅在于是否生成可发布的签名更新包。

至少保留一份与 GitHub 分离的离线加密私钥备份，并把密码存放在独立的受控凭据系统中。记录备份责任人、创建日期和恢复演练日期；不得把私钥、密码或其未脱敏命令输出写入仓库、日志、Actions artifact 或 Release。

## Vendor Plugin 目录与签名

插件目录使用独立 Minisign 密钥，不复用 Desktop updater 密钥。生产私钥由维护者在受控离线环境生成和保管，不在仓库、共享终端或 CI runner 上生成；测试夹具的密钥不能用于发布。

仅专属插件批次需要在 Forgejo 仓库或组织配置以下签名 Secrets：

| 类型 | 名称 | 内容 |
| --- | --- | --- |
| Secret | `STRAVIA_PLUGIN_CATALOG_SIGNING_KEY` | 与仓库公钥配对的加密 Minisign 私钥文本，仅用于签名步骤的临时文件 |
| Secret | `STRAVIA_PLUGIN_CATALOG_SIGNING_PASSWORD` | 私钥的解密密码 |

官方公钥保存在 `backend/crates/stravia-core/assets/stravia-plugin-catalog.pub`，来自 [v0.7.0 的公开公钥资产](https://github.com/Stravia-AI/StraviaPlatform/releases/download/v0.7.0/stravia-plugin-catalog.pub)，并已核对同版目录签名。Core 在 debug/release 构建中直接内嵌该文件；Release 发布同一文件，Docker 随源码构建，不再需要公钥环境变量、Repository variable 或 build arg。此前因缺少公钥停用的官方来源会在下次启动恢复，管理员主动禁用的来源保持禁用。

缺少签名私钥、密码或签名不能由仓库固定公钥验证时，`plugin-release.yml` 停止发布。私钥和密码不进入应用或镜像；轮换官方公钥必须修改仓库并随宿主更新发布，不自动创建替代信任根。

专属插件按变更发布，目录只包含本次实际构建的插件；未变更插件继续从历史 Release 的签名目录发现，不复制旧记录或跨 Release 引用资产。变更检测仅比较插件及其 wasm32 生产与构建依赖闭包（排除 `dev-dependencies` 与仅宿主侧的平台/编解码依赖）、相关共享 guest crate、引用的图标、构建配置与工具链；单独更新宿主版本、标准协议 codec 或宿主平台实现不会触发插件发布。每个组件独立构建以避免选中集合改变 Cargo feature 并集。没有插件变更时不生成目录和插件资产，宿主正常发布。

每次从源码构建 `stravia-tools` 前，先运行 `task build:vendors`，为其 Core 依赖准备 `target/vendor-plugins/manifest.json` 及内置组件。专属插件的选择性构建写入 `target/vendor-plugins-selected/`，不能替代此前置步骤，也不会因此把 `base` 加入公开插件目录。

`plugin-release.yml` 由 `plugins-YYYYMMDD.N` 或 `plugins-YYYYMMDD.N-beta.K` 触发。批次号不是插件版本。选择器只比较已公开且为祖先的插件批次，正式通道忽略 beta，beta 可见两个通道；首次比较以最后一次合并发布 `v0.8.4` 为准。变更涉及的每个专属插件都须在其 `Cargo.toml` 提升包版本（`X.Y.Z` 或 `X.Y.Z-beta.N`），同步 `Cargo.lock`。无变更、未升版或基线无法解析时停止。`stravia-plugin-selection-v1.json` 仅为选择标记，不作为信任根。

正式批次只发正式包，beta 批次只发 `X.Y.Z-beta.N`。选择插件、创建草稿和公开前均核验两个通道的历史签名目录。目录已记录的 `(vendor_id, version)` 即使对应组件资产被删除也不能再次发布。历史分页不完整、缺少 `v0.8.4` 基线或插件批次目录无法验证时停止发布。

发布期间不要人工同时公开同一批插件的 Release，以免在最后一次核验与公开之间引入版本冲突。

在 `backend/vendor-plugins.toml` 逐项声明 `host_version_req = ">=X.Y.Z"`。发布前按下限分组，核对对应 Linux x64 Server 发行包的 `SHA256SUMS`，再将宿主与预览客户端放进仅有回环接口的网络命名空间。Runner 必须允许 `unshare -rn`，无法隔离时发布失败。临时 SQLite 实例对最终 `.wasm` 请求 `/api/v1/vendor-plugins/import`，仅预览，不安装。签名目录仍为 v2，官方仓库 ID 为 `1350654373`。发布后通知 updater 刷新 `plugins`。两条组件线只恢复未公开草稿，不能覆盖公开资产，也不更新 GitHub Latest。

选择规则定向测试：`python3 -m unittest discover -s .github/scripts -p 'test_select_vendor_plugins.py'`。

第三方使用同一 `stravia-tools plugin-catalog` 命令，不必复制官方工作流。准备 JSON 数组作为输入；以下为格式示例，路径、版本和展示名称必须替换为最终组件 descriptor 的真实值：

```json
[
  {
    "file": "dist/workbuddy.wasm",
    "vendor_id": "workbuddy",
    "version": "0.5.0",
    "display_name": "WorkBuddy",
    "host_version_req": ">=0.8.4"
  }
]
```

```bash
stravia-tools plugin-catalog \
  --repository-id "$GITHUB_REPOSITORY_ID" \
  --release-tag "$RELEASE_TAG" \
  --published-at "$PUBLISHED_AT" \
  --input plugin-input.json --output dist/catalog

minisign -S -s "$PLUGIN_SIGNING_KEY_FILE" \
  -m dist/catalog/stravia-plugin-catalog.json \
  -x dist/catalog/stravia-plugin-catalog.json.minisig
minisign -V -p dist/catalog/stravia-plugin-catalog.pub \
  -m dist/catalog/stravia-plugin-catalog.json \
  -x dist/catalog/stravia-plugin-catalog.json.minisig
```

`GITHUB_REPOSITORY_ID` 是仓库数字 ID，不是名称；`host_version_req` 是每项明确的 SemVer 范围，`PUBLISHED_AT` 是 RFC3339 时间。签名前将已保管的对应公钥复制为 `dist/catalog/stravia-plugin-catalog.pub`。工具会准入真实 Component、拒绝身份/版本/展示名称不一致、生成 level-19 单 frame Zstd、回环验证并计算压缩与组件双摘要；不生成或猜测签名密钥。

将目录、公钥、签名和目录列出的所有 `.wasm.zst` 上传到同一 Release，核对完整资产清单后再公开；签名后不要重排或重写 JSON。官方目录只包含八个专属插件，不含内嵌 `base`，也不再附带这些插件的原始 `.wasm`。历史 Release 不补造签名。发布者应经独立渠道公布完整公钥指纹；宿主指纹是 Minisign 公钥二进制 payload 的 SHA-256，不是短 key ID。

updater 的插件路由部署、镜像白名单及 WorkBuddy 发布迁移由相应维护者负责。只有明确 `not_mirrored` 才直连 GitHub；服务故障不回退。来源换钥需要管理员重新信任，官方换钥只能随宿主更新引入。完整契约见[插件市场设计](design/plugin-marketplace.md)。

## 主版发布（`v<version>`，含 base）

三条发布线都使用 `RELEASE_GITHUB_TOKEN` 写入 GitHub。主版使用 Desktop updater 密钥，专属插件使用上文的 Minisign 密钥。`cli-v<version>` 必须高于 `0.8.4`，CLI 不使用这两套密钥。

### Beta 版本号与 Pre-release 规则

- Beta 版本采用极简单阶段递增：`X.Y.Z-beta.N`（点分隔、无前导零、不含 `+build` 元数据，例如 `0.8.0-beta.1` → `0.8.0-beta.2` → `0.8.0`）。
- 确定下一个 beta 版本号时，按 SemVer 比较已发布的最新正式 release 与最新 beta：
  - 若最新已发布版本是 beta，或最新 beta 的 SemVer 高于最新正式 release，直接递增当前 beta 序号（`beta.N` → `beta.(N+1)`）。
  - 否则（最新正式 release 已大于等于所有已有 beta，或尚无 beta），必须显式指明新的目标 beta 版本号。
- Beta 版本在 GitHub Release 上必须标记为 **Pre-release**（`release.yml` 会对带 SemVer prerelease 段的 tag 自动传入 `--prerelease true`，且容器镜像仅推送精确版本标签，不更新 `latest` / 主次版本标签）；若手工创建或编辑 Release，同样必须保持 `Pre-release` 标记。

1. 确保 `Cargo.toml`、`package.json` 和 `backend/apps/stravia-desktop/tauri.conf.json` 版本一致（仓库不再维护 `CHANGELOG.md`，GitHub Release 作为单一事实来源）。
2. 从 `main` 中的目标 commit 创建 `vMAJOR.MINOR.PATCH` 或合法 SemVer prerelease tag。如需人工覆写自动生成的更新说明，可在推送前提前创建带 `bilingual-v1` 双语正文的 GitHub Draft Release，或使用 `git tag -a v<version> -F release-notes.md --cleanup=verbatim` 附带通过 `.github/scripts/release_notes.py validate` 校验的附注正文。
3. 获授权后向 GitHub `origin`（`Stravia-AI/StraviaPlatform`）推送 tag。到 Forgejo `Stravia/StraviaPlatform` 查看 `.github/workflows/release.yml` 的 Actions 和日志（GitHub Actions 自动跳过），核对以下关键阶段：
   - `prepare` 校验版本一致性、发布凭据与更新说明来源（优先级：GitHub Draft > Annotated Tag > CI 自动生成；人工正文若格式非法立即失败，选择自动生成时校验 `RELEASE_NOTES_API_KEY` 非空）。
   - `generate-release-notes` 在不持有 `RELEASE_GITHUB_TOKEN` 与签名私钥的隔离容器中，与六平台构建并行运行只读 `pi`（`@earendil-works/pi-coding-agent`，工具仅限 `read,grep,find,ls`，显式禁用 `bash/write/edit`、MCP、扩展、技能与项目上下文；默认通过 `openai-responses` 协议对接 `stravia/updatelog`），按 `.github/prompts/release-notes.md` 生成中英双语结构化 JSON，经 `.github/scripts/release_notes.py` 确定性校验（中英对等、禁内部实现术语）后渲染为 `bilingual-v1` Markdown（含 `Full Changelog` compare 链接；正式版对比上一个正式版，Beta 对比上一个祖先版本）。
   - `prepare-draft` 将全部平台产物、签名、`stravia-updater.json` 和双语更新说明同步到 GitHub Draft。它与 `publish-image`（`ghcr.io/stravia-ai/straviaplatform` 多架构容器镜像）、`publish-nix-cache`（仅推送 `packages.x86_64-linux.stravia-server` 的最终运行时闭包至 Cachix `stravia-platform`，暂不覆盖 `aarch64-linux`）可并行执行。`publish-release` 等三者成功后才公开 GitHub Release（不在 Forgejo 创建 Release）。公开完成后，若配置了 `UPDATER_WEBHOOK_SECRET`，`publish-release` 会调用 `${STRAVIA_UPDATER_URL:-https://updater.stravia.cn}/api/v1/webhooks/refresh?wait=true` 主动刷新更新分发服务的 Release / 插件缓存并预拉取新版本 `stravia-updater.json`（该通知步骤设置 `continue-on-error: true`，网络瞬断只告警不回滚已发布的 Release）。
   - Forgejo 仓库/组织必须配置 Secrets：`RELEASE_GITHUB_TOKEN`（GitHub PAT，含 `Contents: Read and write`；Forgejo 禁止 secret/variable 以 `GITHUB_` / `FORGEJO_` / `GITEA_` 开头）、`RELEASE_NOTES_API_KEY`（已配置在 `Stravia` 组织级 Secrets，供 CI 中的只读 `pi` 等模型调用复用）、`TAURI_SIGNING_PRIVATE_KEY`、`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`、`CACHIX_AUTH_TOKEN`（用于推送 `x86_64-linux` NixOS 预构建至 Cachix），以及可选的 `CONTAINER_REGISTRY_TOKEN`（含 `write:packages`，未设时回退到 `RELEASE_GITHUB_TOKEN`）和 `UPDATER_WEBHOOK_SECRET`（与 `updater` 服务 `STRAVIA_UPDATER_WEBHOOK_SECRET` 一致，未配置时跳过主动刷新）。可选 Variables：`CONTAINER_REGISTRY_USER`、`RELEASE_GITHUB_REPOSITORY`、`CONTAINER_REGISTRY`、`CONTAINER_IMAGE_NAME`、`CACHIX_CACHE_NAME`（默认 `stravia-platform`）、`STRAVIA_UPDATER_URL`（默认 `https://updater.stravia.cn`），以及覆盖更新日志模型后端的 `RELEASE_NOTES_PROVIDER`、`RELEASE_NOTES_API_BASE_URL`、`RELEASE_NOTES_API_TYPE`、`RELEASE_NOTES_MODEL`、`RELEASE_NOTES_THINKING`。
4. 主版缺少 Desktop updater 签名凭据、`.sig`、平台产物、清单字段或双语更新说明校验失败时，`release.yml` 必须失败。不要通过移除校验、手工上传无签名安装包或发布部分清单来绕过失败。

发布回归必须遵循当前产品契约：已开始的 Responses 流只以单个 `response.failed` 收口，并保留部分输出和原生错误详情；重启恢复用例必须在上游请求仍受事件门控、尚未交付时模拟进程中断，不能以固定延迟或优雅关闭后的已完成请求代替崩溃场景。修复失败后先运行对应定向检查，再重新执行完整发布矩阵。

CI 的 Admin 与 Chromium E2E 共享 `task build:test:services` 生成的 `target/test-artifacts/services/` 产物，通过 `STRAVIA_BINARY` 指向带 `test-harness` 的独立服务副本，支持 loopback catalog 等测试参数。Admin 的开发模式来源用例另用 `task build:test:development` 构建并单独执行。生产副本与开发模式副本独立保存，后续不同 feature graph 的构建不能覆盖正在验证的测试服务。

`stravia-updater.json` 使用版本化 Release asset URL，并内联每个平台 `.sig` 的内容。普通安装包、`.sig`、清单和 `SHA256SUMS` 会一起上传到同一个精确版本 Release。更新分发服务读取该清单后仅把平台下载 URL 重写为自己的下载端点；版本、平台键、签名和下载字节保持不变。

### macOS 发布构建与手动验证

`release.yml` 的 `build-macos-cross` 在 Linux 上用 osxcross 交叉编译，分别上传 `desktop-darwin-aarch64` 和 `desktop-darwin-x86_64` Actions artifacts，每个平台包含：

- `stravia-desktop-v<version>-darwin-<arch>.dmg`：首次安装镜像。
- `stravia-desktop-v<version>-darwin-<arch>.app.tar.gz`：Tauri updater 使用的应用归档。
- 对应的 `.app.tar.gz.sig`：由现有 updater 私钥生成的签名；清单使用 `darwin-aarch64` / `darwin-x86_64` 平台键，不使用 DMG 作为更新包。

`.github/scripts/package_macos_cross.py` 使用 `rcodesign` 进行 Ad-hoc 签名并检查 Hardened Runtime 与 entitlement，生成更新归档、签名和 DMG。交叉打包不执行 macOS 原生 Wasm 运行检查；需在对应架构的 macOS 上另验。

`backend/apps/stravia-desktop/Entitlements.plist` 仅放开 Wasmtime 必需的未签名可执行内存。当前 Wasmtime 使用普通 `mmap` / `mprotect`，不是 `MAP_JIT`，因此仅添加 `allow-jit` 不能覆盖该路径。保留 Hardened Runtime，不添加 `disable-library-validation` 或其他无关豁免；这项权限允许进程执行动态生成的代码，应随 Wasmtime 内存分配策略变化重新评估。

维护者可直接执行 `Stravia.app/Contents/MacOS/stravia-desktop --smoke-test-runtime`。该模式不接受其他参数，在新建的临时目录中走真实 Gateway 启动流程、编译并执行内置 Wasm 插件，确认 Base 插件加载成功后关闭 Gateway、清理目录并退出。远程 Catalog 和更新访问被禁用，不读取用户实例，不启动 WebView。它覆盖签名宿主的可执行页权限，不替代窗口交互、DMG 安装、应用更新或重启验证。

当前没有 Developer ID 签名和 Apple 公证。Ad-hoc 不是 Apple 认证，Tauri updater 签名也不能替代它；从浏览器下载后，Gatekeeper 仍可能阻止首次启动。不得把构建或运行检查通过描述为已经通过 Gatekeeper 或用户安装验证。

当前 Tauri 已默认启用 macOS 透明窗口所需 API，不再设置废弃的 `macOSPrivateApi` / `macos-private-api` 开关；窗口透明与原生视觉效果配置保持不变。

在 Forgejo 手动触发 `ci.yml` 会运行全量 CI，选择 `run_macos_cross_smoke` 可额外开启两种 macOS 架构的交叉构建冒烟。冒烟跳过 updater 签名，不替代六平台发布、生产更新分发或设备安装验证。

旧版 Desktop（包括 0.6.2）的更新清单校验只接受四个平台，会拒绝新增 macOS 后的六平台清单；现有用户需要手工安装首个支持六平台清单的版本，不提供绕过校验的兼容路径。

### 同一提交的 CI 复用

`dev`、`main` push 与版本 tag 仍各自触发工作流，但 `ci.yml` 在 `changes` 阶段会通过 `.github/scripts/reuse_ci.py select` 查询同仓库、精确相同 SHA 的 `main` / `dev` `push` CI。已有成功运行时直接复用；已有运行 ID 更小的排队或执行中运行时，由轻量任务 `wait-reused-ci` 通过 `.github/scripts/reuse_ci.py wait` 等待其成功，并跳过共享重型检查（`check-fast`、`rust-ci`、各 E2E、`windows-cross-smoke`、`windows-kvm-desktop-e2e`）。对于 `push` 事件，`macos-cross-smoke` 仅在 `main` 上执行：当 `main` 复用 `dev` CI 时，`macos-cross-smoke` 仍与 `wait-reused-ci` 并行执行一次；当 `main` 复用另一条 `main` CI 时一并跳过。只有同仓库 `main` / `dev` 的 `push` CI 可以作为证据；其他 SHA、其他仓库、PR、手动 `workflow_dispatch`、失败、取消或跳过的运行均不能作为成功证据。

独立 CI 只等待运行 ID 更小的活跃 CI（避免双分支同时推送时互相等待），`release.yml` 则通过 `.github/scripts/wait_for_ci.py` 等待同提交的 `ci.yml` 通过。API 失败、等待超时、候选运行失败或被取消都会使守门任务失败，不会把未验证的提交报告为通过。PR 始终验证自己的合并结果；显式 `workflow_dispatch` 不复用已有 CI。并发组按工作流、事件和 ref 隔离，避免分支 CI 互相取消或影响 Release。

## 公钥轮换与恢复限制

不能用远端配置替换已安装应用的信任根。轮换时必须：

1. 保留旧私钥可用。
2. 构建一个同时承载迁移逻辑、并仍由旧私钥签名的过渡 Desktop 版本。
3. 确认受支持平台均已安装过渡版本后，才用新私钥签署后续版本。
4. 继续保管旧私钥，直到支持窗口结束。

旧私钥和所有离线备份都丢失后，已有安装无法通过 updater 恢复自动更新链。只能让用户手动安装带新公钥的完整安装包；不得禁用验签或接受旧版本远程下发的新公钥。

## 发布前人工 smoke

使用非生产签名的旧版本到新版本矩阵，在每个平台记录检查、下载、验签、安装、重启和重启后版本：

- Windows x86_64：确认仅出现 NSIS passive 原生进度窗。已保存安装语言时不得额外出现语言选择窗。
- Windows ARM64：确认仅出现 NSIS passive 原生进度窗。已保存安装语言时不得额外出现语言选择窗。
- Linux x86_64 AppImage：确认应用内安装进度、原地替换和 relaunch。
- Linux ARM64 AppImage：确认应用内安装进度、原地替换和 relaunch。
- macOS Intel：确认 DMG 安装、应用归档更新、签名校验和 relaunch；记录首次下载的 Gatekeeper 行为。
- macOS Apple Silicon：确认 DMG 安装、应用归档更新、签名校验和 relaunch；记录首次下载的 Gatekeeper 行为。

Smoke 环境必须把 `STRAVIA_UPDATER_URL` 指向受控更新分发服务，避免未覆盖时访问生产源；显式空值或非法覆盖必须明确失败而不是静默回退。同时验证签名损坏、平台条目缺失、只读 AppImage 和网络失败都 fail closed。没有对应架构设备时，在发布记录中明确写明未验证的平台、原因和风险，不能把另一架构的结果当作替代。
