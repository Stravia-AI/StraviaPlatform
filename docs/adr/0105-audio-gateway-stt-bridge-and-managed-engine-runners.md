---
status: accepted
---

# 音频网关接入、STT Bridge 与受管引擎子进程隔离

补充 [ADR-0061](0061-bind-media-generation-to-routes.md)；对齐 [ADR-0009](0009-add-media-understanding-as-capability-tool.md)、[ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md)、[0091-read-paths-with-colon-selectors-and-plain-fields.md](0091-read-paths-with-colon-selectors-and-plain-fields.md) 与 [ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md)。

首期本地算力引擎聚焦 `audio.cpp`（TTS / STT），需要同时打通 OpenAI 兼容音频网关、平台内置生成与音频理解工具，并根治原生 C++ `ggml` 引擎的三项工程硬约束：上游外部编解码依赖冲突、CUDA 主上下文滞留显存（仅退出进程方能彻底归还）以及非流式 C API 缺失运行中取消原语。

## 决策

- **OpenAI 兼容音频网关、Strict 校验与 Worker 主进程统一编解码**：
  - 开放 `POST /v1/audio/speech`（直连 `audio_speech` Route，支持 `stream_format: "audio"` 与 `"sse"`，显式绕过 `CompressionLayer` 防二次压缩与流式缓冲）与 `POST /v1/audio/transcriptions`（直连 `audio_transcription` Route，≤ 25 MB multipart 音频作为请求级临时 Transfer Payload 绝不入持久化 `ArtifactStore`，Wire 调试日志严禁落盘原始音频字节，流式转写直接复用控制面 `TaskProgress` 推送轻量文本增量）。
  - 执行 Strict 参数校验：目标模型不支持语速、风格指令、时间戳粒度、说话人分离或流式 SSE 时一律明确返回 `400 unsupported_parameter`，绝不静默丢弃；针对硬编码 OpenAI 标准音色名的第三方客户端，在 `WorkerModel` 运营配置提供显式 `default_voice`、`voice_aliases` 与默认关闭的 `fallback_unknown_voice_to_default` 规则。
  - 全部音频解码（9 种封装）、声道混缩、重采样与输出容器编码（`mp3`/`opus`/`flac`/`wav`/`pcm`）统一由 `stravia-worker` 主进程的受限 `spawn_blocking` 池以纯 Rust 编解码器完成：既避免 Platform 承担重媒体 CPU 负载并与未来云端 STT 原样透传对称，又彻底避开上游冲突编解码模块；底层引擎子进程仅收发标准化 PCM 分块与样本级时间戳。
- **`StraviaGenerate` 扩展 `speech` 子类型（补充 ADR-0061）**：
  - 媒体生成按子类型（`image` / `speech`）独立启停，对应 `image_generation` / `audio_speech` Route。模型范围自动派生自已有 Route 与项目访问范围，不再保存单模型绑定或因此限制路由用途修改，见修订后的 [ADR-0061](0061-bind-media-generation-to-routes.md)。
  - `StraviaGenerate(type: "speech")` 通过必填顶层 `model` 明确选择 Route，不暴露供应商推理超参，`input.voice` 省略时采用目标 `default_voice`；输出限定自描述容器格式（禁止无头 `pcm` 进入持久化 `ArtifactStore`），经 `Worker Transfer Grant` 上传校验入库并返回实际 `duration_ms` 与下载链接，全程对齐 [ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md) 有界同步等待与后台交接。
  - API Key 透明注入集合（[ADR-0097](0097-store-api-key-transparent-injections-as-a-set.md)）继续复用单一 `media_generation` 项，按已启用子类型动态裁剪公开工具声明，零破坏既有 Key 配置。
- **`audio-understanding` 双模式与 write-once `Transcript Derivative`**：
  - 在 [ADR-0009](0009-add-media-understanding-as-capability-tool.md) 既有原生多模态音频推理（`native_inference`）之外新增语音转写桥接（`stt_bridge`），分别绑定 `audio_transcription` Route 与文本 `inference` Route，使任意纯文本推理路由均可承接音频理解；上层 `StraviaRead` 契约保持不变，不新增 `:transcribe` 文本选择器（守住 [0091-read-paths-with-colon-selectors-and-plain-fields.md](0091-read-paths-with-colon-selectors-and-plain-fields.md)）。
  - 转写稿以 `(source_artifact_id, stt_route_id, params_hash)` 为键持久化为不可变 `Transcript Derivative`（正文复用 `ArtifactStore` 外置存放，与 Office Markdown Derivative 同构，绝不暴露在 `report.artifacts` 中），既避免多轮追问重复转写，又在切换 STT Route 时自然产出新转写稿；同时补齐移动端/浏览器常见的 `m4a` 与 `webm` 音频容器。
- **薄受管引擎子进程、8 字节 Runner IPC 与取消零冷却污染**：
  - Worker 主进程绝不链接任何 C++ `ggml` 库；通过任务级 `LocalEngineDriver` 抽象按需拉起隔离的薄子进程 `--internal-audio-runner`（运行期 `dlopen(libaudiocpp)`，见 [ADR-0109](0109-tiered-worker-distribution-content-addressed-models-and-sidecar.md)），走 8 字节大端头长度前缀二进制 IPC（Linux/macOS `0700`/`0600` UDS、Windows 当前用户 SID DACL Named Pipe + 32 字节随机会话 nonce 鉴权），并纳入跨平台进程树托管防孤儿残留。
  - 流式任务收到 `TaskCancel` 后在检查点优雅中止并保留热加载模型；阻塞型非流式 C API 或 3 秒未返回终态时由 Supervisor 直接终止 runner 进程树释放 GPU，并确定性向上回报 `TaskErrorCode::Cancelled`，绝不误报 `engine_crashed` 污染路由冷却。
- **`GpuMemoryCoordinator` 多设备双源显存协调与 OOM 自愈**：
  - 每个受管 runner 绑定单设备并严格串行 1 槽位；运行期零 SDK 编译依赖探测 GPU（`dlopen` NVML / Vulkan / Metal / `sysinfo`），按设备独立记账并取「设备账本剩余预算 ∩ 实时空闲显存（如 NVML 空闲 − 512 MiB 预留）」作为有效可分配空间。
  - 大显存设备允许 TTS 与 ASR 多 runner 并存；空间不足时按 LRU 优雅退出空闲 runner 并退出子进程彻底归还 CUDA 主上下文显存（默认空闲 300 秒亦自动退出，兼顾桌面端共存）；若空间被在途任务或宿主机外部进程占满，绝不抢杀在途任务，立即非阻塞返回 `slot_busy`；若运行期发生真实 OOM，回报 `oom` 触发路由切换并在内存中将该 `(model_id, device)` 显存基线上调 `1.25×` 自愈。

## 备选方案与取舍

- **在 Worker 主进程内直接 FFI 调用 `libaudiocpp` 或封装上游 HTTP 服务**：被否。进程内 C++ 崩溃或 OOM 会拖垮整台节点控制面与商业浏览器会话，且无法彻底归还 CUDA 驱动主上下文或中断阻塞推理；封装上游 HTTP 服务则引入冗余前端依赖冲突与端口管理负担。
- **在 Platform 侧完成全部音频转码**：被否。让多租户控制面网关背负重 CPU/内存风险，并破坏与未来云端 STT 透传的对称性。
- **按单源音频 ID 永久锁死转写缓存，或不缓存每次现算**：均被否。单键缓存会导致管理员升级更优 STT Route 后旧音频无法受益；不缓存则让多轮追问反复消耗 GPU。

## 影响与约束

- 低显存单卡在 TTS 与 STT 交替调用时会触发 LRU 驱逐与子进程冷加载开销，但换取了崩溃隔离、空闲零显存占用与确定性取消回收。
- 音频编解码统一驻留 Worker 主进程后，未来接入新的本地音频推理引擎可直接复用全部封装解析、重采样、编码与流式传输链路。
