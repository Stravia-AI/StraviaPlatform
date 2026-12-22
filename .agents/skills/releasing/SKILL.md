---
name: releasing
description: 发布 Stravia 正式版或 beta 预发布版、决定版本号与 Git tag、准备或覆写双语更新说明及核对 GitHub Release 状态时使用。
---

执行或评审 Stravia 版本发布时的操作流程。签名密钥、插件目录、macOS 验证与发布流水线细节见 `docs/releasing.md`，面向用户的中英双语更新日志写作口径见 `.github/prompts/release-notes.md`，不在本文件重复。

## 1. 确定版本号

先确定发布线。三条线都只从 `origin/main` 的祖先提交发布，创建和推送 tag 前必须获得用户明确授权。

- 主版（含 base）：`v<version>`，SemVer 2.0，不含 `+build`。`release.yml` 使用 Desktop updater 签名。下文仅适用于主版。
- 专属插件：`plugins-YYYYMMDD.N` 或 `plugins-YYYYMMDD.N-beta.K`。按 `docs/releasing.md` 的插件流程逐包升版，正式批次仅发正式包，beta 批次仅发预发布包。`plugin-release.yml` 使用独立 Minisign 目录签名。
- CLI：`cli-v<version>`，版本取自 `backend/apps/stravia-cli/Cargo.toml` 且必须高于 `0.8.4`。按 `docs/releasing.md` 的 CLI 流程核对六包与独立 `SHA256SUMS`。`cli-release.yml` 不使用上述两套签名密钥。

### Beta 版本号规则（极简单阶段递增）

- 格式固定为 `X.Y.Z-beta.N`（如 `0.8.0-beta.1` → `0.8.0-beta.2`），点分隔纯数字序号且无前导零（保证 `semver::Version` 按数值排序：`beta.2 < beta.10 < X.Y.Z`）。
- 以仓库已发布的版本为准，按 SemVer 比较最新正式 release 与最新 beta：
  1. **最新已发布版本是 beta**，或**最新 beta 的 SemVer 高于最新正式 release**（例如最新正式版 `0.7.7`、已有 `0.8.0-beta.2`）→ 继续递增该 beta 序号（`0.8.0-beta.3`）。
  2. **否则**（最新正式 release 已大于等于所有已有 beta，或尚无 beta）→ **必须显式指明新的目标 beta 版本号**（如 `0.7.8-beta.1` 或 `0.8.0-beta.1`），不自行猜测下一正式版是 minor 还是 patch。

完成标准：目标版本号唯一确定，且严格高于同通道已有版本。

## 2. 同步仓库版本号

将以下三处版本号更新为完全一致的 `<version>`（仓库不再维护 `CHANGELOG.md`，GitHub Release 是版本更新说明的唯一事实来源）：

- `Cargo.toml`（`[workspace.package].version`）
- `package.json`
- `backend/apps/stravia-desktop/tauri.conf.json`

完成标准：三处版本号与目标 `<version>` 逐字一致。

## 3. 更新说明来源（自动生成与人工覆写）

发布流水线按以下优先级确定 `bilingual-v1` 双语 Release Notes：

1. **GitHub Draft Release 优先**：若目标 tag 在 GitHub 已有非空 Draft 正文，流水线会直接校验并保留它。
2. **Annotated Git Tag 次之**：若本地希望随 tag 提交手写双语说明，须遵循 `.github/prompts/release-notes.md`，用 `python3 .github/scripts/release_notes.py render-json` 生成并用 `validate` 校验通过，再以保留 `#` 标题的方式创建附注 tag：
   ```bash
   git tag -a "v<version>" -F release-notes.md --cleanup=verbatim
   ```
3. **CI 自动生成（默认路径）**：普通轻量 tag 推送后，`release.yml` 的隔离任务 `generate-release-notes` 会在无发布/签名凭据的只读容器内调用 `pi`（模型 `stravia/updatelog`）生成面向用户的中英双语 JSON，经 `release_notes.py` 确定性校验与渲染后自动随 Release 公开。

注意：若人工提前在 GitHub Draft 或 Annotated Tag 中写入正文但未通过 `bilingual-v1` 校验，`prepare` 阶段会立即失败，不会静默覆写。

## 4. 创建与推送 Tag（需用户明确授权）

- 仅从 `origin/main` 祖先提交创建 `v<version>` tag 并推送到 Forgejo 主仓，触发 `.github/workflows/release.yml`。
- 未经用户明确授权，不执行 `git push` 或发布操作。

## 5. 核对 GitHub Release

- **双语更新说明**：确认正文包含 `zh-CN` 与 `en` 完整双语区块、表达面向用户且无内部实现术语泄露，末尾附有正确的 `Full Changelog` 对比链接（正式版对比上一个正式版，Beta 对比上一个祖先版本）。
- **Beta 预发布版**：确认标记为 **Pre-release**，且容器镜像仅推送精确版本标签，不覆盖 `latest` 或主次版本标签。
- **正式版**：确认未标记 `Pre-release`，且六平台 updater 产物、`.sig`、`stravia-updater.json`、`SHA256SUMS` 均已上传并完整。

完成标准：GitHub Release 的双语说明、`Pre-release` 标记、容器标签与资产清单均与目标版本类型一致。
