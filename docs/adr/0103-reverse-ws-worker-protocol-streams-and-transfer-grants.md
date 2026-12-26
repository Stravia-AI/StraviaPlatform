---
status: accepted
---

# Platform 与 Worker 反向 WebSocket 控制面、独立数据流与 Transfer Grant 契约

对齐 [ADR-0048](0048-separate-artifact-references-from-transfer-grants.md)、[ADR-0050](0050-configure-s3-direct-download.md)、[ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md) 与 [ADR-0093](0093-split-controlled-network-into-stravia-net-with-major-version-admission.md)。

Platform 需要统一纳管位于 NAT/防火墙后的远程 GPU 节点与本机 `Managed Sidecar Worker`，同时承载低延迟控制信令、高带宽流式音频/商业版实时音视频以及最高 100 MiB 的大对象传输，并在首期单实例实现下保持未来向多实例（HA）演进的线协议兼容性。

## 决策

- **独立 `/worker/v1/*` 命名空间、绑定与常驻分离、Sidecar 统一回环**：
  - 全部 Worker 机器通信独立挂在 `/worker/v1/*`，与浏览器管理面 `/api/v1/*` 和外部推理面 `/v1/*` 物理分离，便于反向代理单独配置长连接超时与内网准入。
  - 远程节点通过一次性短期 `Worker Enrollment Token`（`swe_*`，15 分钟 TTL）调用 `POST /worker/v1/enroll` 在单事务内原子换取节点长期 `Worker Credential`（`swk_<key_id>.<secret>`，支持在线 5 分钟双密钥平滑轮换、吊销及保留 `worker_id` 重绑）；所有凭据强制经 `Authorization: Bearer` 请求头传递，严禁出现在 URL query 中。
  - `Managed Sidecar Worker` 统一经 `127.0.0.1` loopback HTTP/WS 配合每进程临时引导密钥（`swb_*`）连入，不平行维护 UDS 与 Windows Named Pipe 两套控制面传输栈。
  - 凭据认证失败或节点已吊销直接在 HTTP Upgrade 返回 `401`/`403`；认证通过后的协议/业务准入失败（如 `protocol_version.major` 不兼容、CE 超单节点配额）先完成 Upgrade，经首轮 `HelloAck::Rejected` 返回结构化诊断后再以明确 Close Code 关闭，防止反代吞掉错误正文。协议版本沿用 [ADR-0093](0093-split-controlled-network-into-stravia-net-with-major-version-admission.md) 主版本严格匹配、同主版本协商次版本与特性交集的准入纪律。
- **1 条纯 JSON 控制面 WS + 按需零拷贝独立二进制数据流 WS**：
  - 常驻控制面 `GET /worker/v1/ws` 仅传输纯 UTF-8 JSON Text 帧（单帧上限 8 MiB、单连接出站上限 128 帧、所有任务一律携带相对剩余 `timeout_ms` 免疫跨机时钟漂移），承载握手、15 秒心跳 / 45 秒失联判定、事件驱动增量上报（`CapacityUpdate` / `InventoryUpdate`）、核心任务、`ModelDownload*` 长生命周期消息族，以及面向商业扩展的命名空间化 `Worker Extension Channel`（`ExtRequest` / `ExtResponse` / `ExtEvent` / `ExtCancel`，CE 零商业字段）。
  - 高带宽媒体流（核心可靠有序 TTS 音频流 `core.tts` 与商业版实时可丢帧音视频流）由控制面下发 `OpenStream` 后按需建立独立 `/worker/v1/streams/{stream_token}`（30 秒单次消费令牌 + Worker Bearer 双重鉴权），Upgrade 后零拷贝交接给对应流处理器，彻底隔离控制信令与高带宽媒体流的 TCP 队头阻塞，且无人观看或非流式时零额外连接。
- **相对路径默认解析的双向鉴权 `Worker Transfer Grant`**：
  - 遵循 [ADR-0048](0048-separate-artifact-references-from-transfer-grants.md) 分离资源引用与短期授权的原则，设立独立于客户端 Artifact Grant 的 `/worker/v1/transfers/{token}`（默认下发相对路径由 Worker 按 `platform_base_url` 解析，消除内网/容器回调基址配置；15 分钟 TTL、绑定 `worker_id` + `task_id` 且复验 Worker Bearer，流式 I/O ≤ 100 MiB 并显式绕过请求/响应压缩中间件）。
  - 源下载在管理员显式启用外部可达对象存储时可下发受控 S3 SigV4 预签名直连 URL（对齐 [ADR-0050](0050-configure-s3-direct-download.md)）；产物上传首期统一经 Platform 流式校验体积、魔数与 SHA-256 入库 `ArtifactStore` 后返回不透明 `upload_receipt` 并消费令牌，完整守住 Platform 的 `Principal` 与存储主权。
- **四类标准错误、60 秒闪断无损对账与取消对齐**：
  - 任务错误收敛为四类：容量/状态拒绝（快切不计冷却）、执行故障（计入重试与冷却）、调用方输入非法（4xx 不重试）与授权/取消终止，直接驱动 [ADR-0104](0104-worker-engine-targets-and-physical-unit-billing.md) 路由容错。
  - 同 `worker_id` 新连接鉴权通过采用 Last-Connect-Wins 原子替换旧连接并主动关闭旧连接，杜绝半开僵尸连接阻塞重连。
  - 断连进入 60 秒重连宽限窗：同 `runtime_id` 且同 `platform_process_id` 闪断重连时按在途/未确认任务清单无损对账，Worker 直至收到 `TaskAck` 才释放已完成结果缓存；若 `runtime_id` 变更（Worker 崩溃重启）或 `platform_process_id` 变更（Platform 重启），双端立即秒级清理无需等满 60 秒；超窗双方各自回收 GPU 槽位与活跃扩展会话。
  - 取消传播严格对齐 [ADR-0082](0082-expose-queryable-tool-executions-after-bounded-wait.md)：平台工具在 `handed_off_at` 同步等待窗内断连立即下发 `TaskCancel`，转入后台交接后客户端断连绝不取消直至自然终态或 900 秒硬超时；非后台交接的同步音频网关接口在客户端断连时立即取消。
- **面向多实例（HA）的最小协议不变量**：持久化 `instance_id` 与每进程临时 `platform_process_id` 分离；`task_id`、`stream_id`、`upload_receipt` 一律使用全局唯一 UUIDv7；`Worker Transfer Grant` 持久化令牌哈希且 `stream_token` 不依赖单进程裸内存指针；内部连接注册表抽象为异步 trait 供未来平滑替换为分布式路由。

## 修订：控制面与运行态读取

- 删除涵盖 38 个方法的连接注册表接口。`WorkerControlPlane` 统一负责准入、连接与派发；未来多副本的路由和转发也由它处理，不要求调用方选择实现。
- 路由只依赖 `WorkerRuntimeView` 的四个同步方法：读取单个或全部本机快照、订阅状态或容量通知。事务内读取不等待外部 I/O，但快照不保证后续派发时仍有容量。
- 管理操作通过 `with_admission_lock` 闭包与 Hello 串行，复核配额、提交切换并摘除旧连接。不向调用方暴露锁，也不在临界区等待对端响应。

## 备选方案与取舍

- **在单一控制面 WS 内复用传输音视频流与大文件分片**：被否。高带宽媒体流阻塞心跳与取消控制帧易触发误断连，同时迫使 CE 通用协议层感知商业版实时视频丢帧背压逻辑。
- **由 Platform 主动直连远程 Worker 监听端口**：被否。NAT 后个人 GPU 与私有网络节点难以穿透入站，且扩大宿主机攻击面。
- **本机 Sidecar 单独采用 UDS / Named Pipe 控制面**：被否。增加跨平台双传输栈维护与诊断差异，loopback HTTP/WS 配合每进程随机引导密钥已达成同构安全。

## 影响与约束

- 反向代理只需为 `/worker/v1/*` 放行 WebSocket Upgrade、流式传输与常规超时（15 秒心跳已低于 60 秒默认读超时），无需为大文件传输放宽全局请求体压缩限制。
- 长生命周期的 `Worker Model Download Job` 使用独立控制面消息族，豁免 60 秒推理断连强杀规则（见 [ADR-0109](0109-tiered-worker-distribution-content-addressed-models-and-sidecar.md)）。
