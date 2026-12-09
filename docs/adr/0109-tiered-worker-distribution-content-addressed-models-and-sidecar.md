---
status: accepted
---

# StraviaWorker 分层按需分发、内容寻址模型池与跨平台 Sidecar 托管

对齐 [ADR-0039](0039-pin-tauri-updater-signing-key.md)、[ADR-0058](0058-own-connect-client-apply-in-desktop.md) 与 [0091-authenticate-plugin-catalogs-and-pin-install-origins.md](0091-authenticate-plugin-catalogs-and-pin-install-origins.md)。

`StraviaWorker` 需要同时覆盖多 OS/GPU 加速后端、体积超过 1 GiB 的商业版 `StraviaIris` 运行时、数 GB 级开源本地模型权重，以及 `Stravia Desktop` 桌面自管与单机 `Server` 容器/服务伴生两类单机形态。将重型资产随主程序打包、人工维护模型目录或重打包第三方推理引擎，都会导致分发膨胀、发版耦合与持续维护负担。

## 决策

- **两层按需分发与信任根分层**：
  - **第一层（极轻纯 Rust `stravia-worker` 主程序）**：不含 C++ 引擎与 CEF，每个 OS/Arch 仅单一产物；Desktop 安装器始终保持零闭源二进制与零重型资产，官方容器收敛为唯一极简非 root（UID `65532`）镜像。
  - **第二层 A（Stravia 自研 `Worker Runtime Component`：`stravia-worker` 核心与 EE `iris-bundle`）**：设立独立于 [ADR-0039](0039-pin-tauri-updater-signing-key.md) 桌面更新公钥与 [0091-authenticate-plugin-catalogs-and-pin-install-origins.md](0091-authenticate-plugin-catalogs-and-pin-install-origins.md) 插件市场公钥的官方 **Worker Runtime Minisign 公钥**强验签（含离线导入）。所有升级写入不可变版本目录并经 `active.json` 原子切换，新版本完成 `HelloAck` 验活后再垃圾回收旧目录、连续启动失败自动回滚；热切换内部组件仅排空对应能力槽位，不重启主进程。
  - **第二层 B（第三方 `Upstream Engine Runtime`：`audio.cpp` `libaudiocpp`）**：**零重打包、零发版耦合**。由薄子进程 `--internal-audio-runner` 在运行期经 `dlopen`/`LoadLibrary` 加载官方预编译动态库，校验上游 GitHub Releases 原生 `sha256` 摘要与 `audiocpp_abi_version()` 主版本兼容。CE 直连上游 GitHub Releases（支持标准出站代理与离线导入，不支持自定义 GitHub 镜像前缀）；EE Pro（及有效维护期可选联网 Enterprise）经无状态验签 `StraviaUpdater` 按数字仓库 ID 白名单加速（按 tag 聚合不可变 `specs-bundle.json` 全地域直出，二进制资产大陆边回源边缓存、境外 `302` 零出站带宽，并单设 `worker-engines` 缓存子配额防止大型 CUDA 包冲刷既有缓存）。
- **`iris-bundle` Linux 两级 `syslibs/` 隔离与 `Preflight Doctor`**：
  - 正式 `iris-bundle` 剔除开发期重复副本，**严禁**捆绑 `glibc` 与高版本 `libstdc++`，并在低基线 glibc 环境构建。
  - 将依赖库拆分为纯用户态 `syslibs/core/` 与按宿主机缺失才补齐的 `syslibs/gpu-fallback/`，仅定向注入 `iris-remote-worker` 子进程的 `LD_LIBRARY_PATH`，绝不污染 `stravia-worker` 主进程或音频引擎 CUDA/Vulkan 驱动。
  - 下载重型组件前强制执行本地 `Preflight Doctor`（校验 OS/Arch、≥ 2× 解压空间、Linux 非特权 userns 与 GPU 驱动就绪度），不满足前置条件时阻止盲下并给出可行动指引。
- **零官方模型目录、内容寻址模型池与分级强校验**：
  - 不自建官方 Worker 模型目录（不扩张 [ADR-0018](0018-use-revisioned-stravia-model-catalog.md) 承担海量开源音频权重翻译与重签），改为「上游引擎 `model_specs` 按版本去重缓存 + 远端 Hub（Hugging Face / HF-Mirror / ModelScope）实时搜索与白名单清洗 Model Card + 本地文件离线导入」三条零维护发现路径。为避免客户端串行拉取上百个上游 spec 及跨 Hub 文件树超时，`StraviaUpdater` 对外公开只读免鉴权的预融合元数据快照端点（`/api/v1/worker-catalog/index.json` 与 `/api/v1/worker-catalog/{engine_id}/{tag}.json`，仅预聚合 `model_specs` 与 HF/ModelScope 文件树大小、SHA256、镜像可用性及发布时间，约 100 KB gzip + ETag，支持 SWR 缓存与不可达时并发直连回退）；模型权重本身仍始终由目标 Worker 直连远端 Hub（优先官方 ModelScope `audio-cpp/*` 同名镜像）下载，绝不经 `StraviaUpdater` 中转。
  - 以具体安装变体作为一等 `WorkerModelId`（支持同家族多量化档位共存）；权重文件始终由目标 Worker 直连远端 Hub 并发 Range 下载（支持多镜像 256 KiB 探针测速择优与失败切换），绝不经 Platform 或 `StraviaUpdater` 中转。
  - 底层采用 `<runtime-root>/models/blobs/sha256/` 内容寻址池实现跨模型共享组件去重，强制分级校验（LFS/ModelScope 全量 `sha256`、HF 非 LFS 小文件 `size` + Git blob SHA-1、`.gguf`/`.safetensors` 魔数预检）、下载前净增量磁盘预检、原子提交与硬链接优先视图物化及引用计数 GC。
  - 非商用/条件/Gated 权重在实例内首次下载前强制弹出许可确认并持久化；Gated Hub Token 由 Platform 加密托管，仅在命中受限仓库时内存瞬时下发 Worker、绝不落盘、仅向精确官方域附带 `Authorization` 并在跨主机重定向时自动剥离。
  - `Worker Model Download Job` 走独立于推理任务的长生命周期控制面消息族（单节点默认串行 1 任务防空间与带宽争抢），免疫 60 秒推理断连取消误杀并在重连后自动续传。
- **Server 外部伴生 vs Desktop 宿主直管与三平台零孤儿进程树**：
  - `stravia-server` 绝不内置子进程监管器或二进制下载器：单机 Server 统一采用外部编排伴生模式（Docker Compose / systemd / NixOS），Server 每次启动原子写入 `0600` `sidecar-bootstrap.json`（含固定 `worker_id` 与每进程临时引导密钥），伴生 Worker 轮询读取并在重连时跟进轮换，且**不做**本地共享卷 Artifact 旁路（100% 复用 [ADR-0103](0103-reverse-ws-worker-protocol-streams-and-transfer-grants.md) Transfer Grant）。
  - `Stravia Desktop` 侧严格区分可迁移只读资产目录 `<runtime-root>` 与实例独占状态 `<data-dir>/worker-state/`，默认懒启用；经受控 stdin JSON 行通道传递临时引导密钥与动态端口切换指令（支持端口变更 60 秒内无损重连），EOF 兼作父进程死亡哨兵；依据 Worker 确定性退出码（`0` 正常、`1` 可恢复退避熔断、`2` 配置非法、`10` 协议 `major` 不兼容停循环置 `upgrade_required`、`11` 凭据吊销）精确驱动监管状态机。
  - 三平台进程树强制零孤儿回收：Windows 嵌套 Job Object（`KILL_ON_JOB_CLOSE`）、Linux `process_group` + `PR_SET_PDEATHSIG` + stdin EOF、macOS `process_group` + `kqueue`/stdin EOF（同时满足 Apple Silicon Mach-O 代码签名要求）。

## 备选方案与取舍

- **将 `audio.cpp` 多后端与 `iris-bundle` 重打包并随 Desktop 安装器或主容器内置**：被否。主产物膨胀至数 GB 且被迫维护多套 GPU/Iris 镜像，上游引擎每发补丁都要联动发布整个 Stravia 产品。
- **由 Stravia 集中维护官方模型目录并经中心服务中转大权重**：被否。持续追踪上百个音频模型家族及社区微调成本高昂，且中转大权重引入不可控带宽与许可风险。
- **在 `stravia-server` 内部直接托管 Worker 子进程并走本地共享卷直读 Artifact**：被否。违背容器单职责编排，难以独立配置 GPU 直通与 `/dev/shm`，且引入容器路径映射与权限隔离破口。

## 影响与约束

- `Stravia Desktop` 与独立 Worker 的宿主级操作边界通过专属 Tauri IPC 与在线 HTTP API 彻底解耦（见 [ADR-0110](0110-worker-dual-ledger-migrations-console-ia-and-desktop-ipc.md)）。
- Phase 1 先完成两层分发、内容寻址模型池、Server 外部伴生与 `StraviaUpdater` 加速；Phase 3 在 Desktop 补齐宿主监管器与目录迁移闭环，在线资产管理协议完全复用。
