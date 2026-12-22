---
name: releasing
description: 发布 Stravia 主版、专属插件批次或独立 CLI，选择稳定版／beta 版本与 tag，调整 host_version_req、验证最低宿主、处理插件回滚、覆写双语更新说明、核对 GitHub Release 与 updater 刷新时使用。
---

## 1. 先定发布线和通道

从仓库根目录操作。签名、构建与人工 smoke 见 [发布手册](../../../docs/releasing.md)。按目标选一行，只执行对应分支，再走共同发布门禁。

| 发布线 | 稳定版 / beta tag | 工作流 |
| --- | --- | --- |
| Desktop、Server、内嵌 `base`（Nix Server 另随附全部专属插件） | `vX.Y.Z` / `vX.Y.Z-beta.N` | [release.yml](../../../.github/workflows/release.yml) |
| 8 个专属插件中的变更集 | `plugins-YYYYMMDD.N` / `plugins-YYYYMMDD.N-beta.K` | [plugin-release.yml](../../../.github/workflows/plugin-release.yml) |
| 独立 `stravia-cli` | `cli-vX.Y.Z` / `cli-vX.Y.Z-beta.N` | [cli-release.yml](../../../.github/workflows/cli-release.yml) |

只在同一产品或同一插件内按 SemVer 比较，数字序号无前导零；`beta.2 < beta.10 < 正式版`。不用 `+build` 升版。修改 crate 版本后同步 `Cargo.lock`。GitHub Release 中带 prerelease 的版本及 beta 批次必须标为 **Pre-release**，稳定版不得标记。

### 主版

仅比较已公开的主版，目标须高于同通道已有版本。

- 稳定版：按用户授权的 `X.Y.Z` 目标校验，不带预发布后缀。
- 仅在选择下一个 beta 时：若最新发布的是 beta，或最高 beta 高于最高稳定版，继续递增该 beta 序号；否则请用户明确新目标，如 `0.9.0-beta.1`，不猜 minor 或 patch。
- tag 去掉 `v` 后须与 `Cargo.toml` 的 `[workspace.package].version`、根 `package.json` 和 `backend/apps/stravia-desktop/tauri.conf.json` 完全一致。[Nix Server](../../../nix/package.nix) 还随附全部专属插件，但各插件仍用各自 crate 的独立版本。不要随主版联动升版。
- `prepare` 按非空 GitHub Draft 正文 → 附注 tag 正文 → `generate-release-notes` 只读 `pi` 自动生成的顺序取双语说明。人工正文未通过 `bilingual-v1` 校验即停止。覆写时按[写作规范](../../../.github/prompts/release-notes.md)准备 JSON，使用 `.github/scripts/release_notes.py` 的 `render-json --input … --tag … --base-tag … --output …` 和 `validate --file …`；获授权后用 `git tag -a` 的 `-F` 与 `--cleanup=verbatim` 保留标题。
- 验收 `zh-CN`、`en` 与 `Full Changelog`（稳定版对上一稳定祖先，beta 对上一主版祖先）、四个 Server 包、六平台 Desktop 更新包与 `.sig`、`stravia-updater.json` 和 `SHA256SUMS`。beta 容器只推精确版本，不更新 `latest` 或主次版本标签。

### 专属插件：先选包，再验证最低宿主

1. 批次号是有效日期加序号，不是包版本。[选择器](../../../.github/scripts/select_vendor_plugins.py)取最近已公开的祖先批次：稳定通道忽略 beta，beta 可见两通道；无候选回到最后合发的 `v0.8.4`。无变更不发，缺基线则停止。
2. 依 [backend/vendor-plugins.toml](../../../backend/vendor-plugins.toml) 的 `package` 定位每个非内嵌 crate，在各自 `Cargo.toml` 显式维护独立版本（拆分起点 `0.8.4`），不能继承 workspace。检查 wasm32 生产和构建依赖闭包、图标、构建配置及工具链；共享 SDK 或 contract 输入变化会改变依赖它的插件指纹。打批次 tag 前，所有指纹变化的包都须高于各自基线。稳定批次只收 `X.Y.Z`，beta 批次只收 `X.Y.Z-beta.N`，不可混发。
3. `host_version_req` 只在上述 TOML 逐包维护，当前 `>=0.8.4`。仅在以下情况手动抬到最早满足要求的已发布稳定宿主 `>=X.Y.Z`；若尚未发布，先发主版。
   - 组件要求更高的 WIT 导入或 canonical 代际。
   - 旧宿主会严格拒绝新增 JSON 字段、`egress_shape`、枚举值或闭集能力。
   - 正确运行依赖宿主新增的安全检查或退役通道保护。

   `serde(default)` 等能安全降级的兼容扩展不抬下限。保持签名目录 `schema_version=2`、`wit_version="0.6.0"`，不靠改目录格式表达最低宿主。
4. `build-vendor-plugins` 执行 `bootstrap_toolchain.sh` 后须能使用 `minisign`、`ip` 和 `unshare`，runner 须允许 `unshare -rn`。生成目录后、签名前，[反向准入脚本](../../../.github/scripts/preview_vendor_plugins.py)按 `min_host` 分组，用对应历史 Release 的 `SHA256SUMS` 校验 Linux x86_64 GNU `stravia-server` 包。客户端与历史宿主同处仅有 `lo` 的命名空间，临时 SQLite 下将最终 `.wasm` 送到 `/api/v1/vendor-plugins/import` 只预览，逐包核对 `vendor_id` 和 `new_version`。任一步失败即阻断，不得换当前宿主、弱化检查或裸跑回退。
5. 选择时、同步草稿前和公开前，跨两通道分页核查已公开历史。用[仓库固定公钥](../../../backend/crates/stravia-core/assets/stravia-plugin-catalog.pub)验签 `stravia-plugin-catalog.json`，按 `(vendor_id, version)` 查重；即使资产被删也不能复用版本或同版换包。选择标记不是信任根。历史不完整、扫描期间变化或应有的目录无法验签时停止。匿名扫描易耗尽 GitHub 60 次/小时额度；CI 选择与发布步骤必须将 `secrets.RELEASE_GITHUB_TOKEN` 映射到 `GITHUB_TOKEN`，不打印凭据。

### 独立 CLI

`backend/apps/stravia-cli/Cargo.toml` 的显式版本须与 tag 去掉 `cli-v` 后一致，严格大于 `0.8.4`（已随主版发过）。按发布手册用 `.github/scripts/package_cli.py` 的 `pack`、`smoke`、`check` 验证 Linux、macOS、Windows 各 x86_64 和 ARM64 六包。CI 仅在 Linux x64 原生冒烟，其他原生记录单列。核对独立 `SHA256SUMS`；仅供手动安装，不做自更新，不进 Desktop 清单或 Server 镜像，不用 Desktop 或插件目录签名密钥。

## 2. 推送前与公开门禁

- 混发前核实独立 updater 部署包含 `cc85d00`：混合 Release 分页须隔离组件，`/latest` 只认稳定主版。无法确认时暂停混发。
- 核对目标 SHA 属于 `origin/main` 历史。创建 tag、推送或发布须先取得用户明确授权。StraviaPlatform 推送到 GitHub `origin`（`Stravia-AI/StraviaPlatform`）；到 Forgejo `Stravia/StraviaPlatform` 查看 Actions 和日志，GitHub Actions 跳过。确认同 SHA 的 CI 成功。
- 两条组件线各自用固定 concurrency 组 `plugin-release`、`cli-release` 跨 tag 串行，`cancel-in-progress: false`；主版按 ref 分组。不要绕过 CI 同时人工公开，避免最后一次查重后产生冲突。
- 两条组件线经 [publish_component.sh](../../../.github/scripts/publish_component.sh) 汇总校验和，设置 `make_latest=false`。三线共用 [release_api.py](../../../.github/scripts/release_api.py)：只恢复 `draft=true` 且无 `published_at` 的草稿，禁止将已公开 Release 改回 draft 或覆盖其资产。公开前分页核对远端资产名、数量、大小与本地产物完全一致；插件还须下载远端目录，用固定公钥验签并与本地目录逐字节比对。任何不符均停止。

## 3. 刷新与故障恢复

- 插件公开后核对官方目录 `repository_id=1350654373` 和 updater 刷新结果。配置 `UPDATER_WEBHOOK_SECRET` 时，工作流向 `/api/v1/webhooks/refresh?wait=true` 发送 `scope=plugins` 与 `tag`，不发送仓库 ID；显式指定官方仓库刷新时用 `scope=plugins` 和 `repository_id=1350654373`，不用主版的 `scope=all`。通知允许失败，CI 绿色不证明缓存已刷新。
- 插件回滚：仅在获授权的实例记录「插件来源」中官方源的「自动更新」开关原值，原先开启才暂停。修复或还原代码后向前发布更高版本，确认签名、最低宿主准入和更新发现正常后逐实例恢复开关原值。不要依赖本地 `plugins/artifacts/` 仍有旧包。

所有发布线交付时列出 tag、SHA、Release、资产与通道核验结果，单列未验证项。
