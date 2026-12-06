# ADR-0112: 常开飞行记录器（Always-On Flight Recorder）与全平台操作诊断

- 状态：已采纳（修订 ADR-0063、ADR-0077）
- 日期：2026-12-06

## 背景

ADR-0063 与 ADR-0077 引入了手动开关控制的进程态四方向 Wire Debug 与单 Trace 明文 JSONL 落盘。实际排查中暴露三类根因缺口：

1. **偶发故障不可复现**：Debug 默认关闭且重启重置，首次故障（上游异常、路由回退、偶发协议不兼容）发生时没有记录；长期开启又导致明文 JSONL 与多轮对话历史重复写入，磁盘膨胀且热路径序列化开销明显。
2. **非推理平台操作黑盒**：OAuth 刷新与登录会话、模型同步、连接测试、额度采样、插件生命周期、内置 MCP 与进程 panic 不在推理 `RunObserver` 生命周期内，出错后缺少结构化因果链、脱敏网络交互和上下文日志。
3. **排障信息与性能采样耦合**：性能 span 录制被绑定到 Debug 开关，无法在常开低开销诊断的同时独立控制短期性能录制。

## 决策

1. **常开飞行记录器替代手动 Debug 开关**
   - 移除 `PUT /api/v1/observations/debug` 开关接口，保留 `DELETE /api/v1/observations/debug` 手工清空诊断存储与 `GET /api/v1/observations/debug` 只读状态返回（`always_on`、`rolling_window_secs`、`rolling_bytes`、`pinned_bytes`、`pinned_error_count`、`retention_days`）。
   - 热路径采用零 `serde_json::Value` 序列化轻量帧（`RawTraceEvent` / `WireHeaders::Pairs`）通过有界非阻塞通道交由后台写入，队列满立即丢弃并标记 `partial`，不阻塞主请求。
   - 性能 span 录制解耦为独立按需接口 `GET/PUT /api/v1/performance/recording`，最长 15 分钟自动到期停止。

2. **双区生命周期（1 小时滚动池 + 错误自动固化）**
   - 所有正常请求与平台操作写入 `diagnostics/observation-debug/rolling/<bucket>/`（10 分钟时间分桶，保留 1 小时，按整桶 `rm -rf` 零扫描淘汰）。
   - 当推理运行失败、被拒、存在失败尝试后恢复、出现观测缺口，或平台操作错误终结时，自动固化至 `pinned/`（含 `PinnedManifest`、运行环境快照、稳定错误指纹、结构化错误因果链与 `[-2s, +0.5s]` 进程环形日志窗口）。
   - 推理运行触发 OAuth 预刷新或 401 刷新时记录 `linked_op_id`，推理失败时级联固化对应平台操作 Trace。
   - Pinned 推理 Trace 随数据库所属 Interaction/Rejection 删除同步清理并定期执行孤儿回收；PlatformOp Pinned 记录遵循 `log_retention_days` 与单主体 20 条上限。

3. **共享 Content Store 引用替换与 FastCDC + Zstd CAS**
   - 已写入 `content_store` 的 ≥512B 载荷在帧内只存摘要引用（`ContentRef`）；固化时检查引用是否仍受所属 Interaction 保护，仅对未受保护正文回填至 Pinned CAS。
   - 非 Content Store 大载荷按同桶/Pinned 作用域 FastCDC + Zstd 去重（Base64 媒体走快速路径直压），流式 SSE 增量按帧合并；Bundle 导出（`interaction` / `rejected_request` / `platform_op`）无损还原标准 JSONL。

4. **全平台操作统一采集与白盒检查点**
   - 将 `VendorNetwork` 依赖从推理专用 `RunObserver` 泛化为 `OperationSink`，推理（`RunObserver`）与平台操作（`PlatformOpHandle`）共享同一采集底座。
   - 推理管线增补 6 类白盒决策检查点（入站解析、归属、Hook/脱敏、路由选路、协议转换/投影、耗时瀑布与排障头）。
   - `oauth_refresh` / `oauth_session` 域在入队前强制执行确定性字段脱敏；新增 `GET /api/v1/observations/platform-errors[/{id}[/debug-bundle-tickets]]` 与 WebUI `/logs`「平台错误」视图。
   - 安装链式 panic hook 将脱敏崩溃遗言原子落盘至 `observation-debug/crashes/`，下次启动自动导入为 `process_crash` 平台错误。

## 权衡与风险

- 滚动池固定 1 小时窗口、单文件二进制帧格式与旧明文 `traces/<id>.jsonl` 不兼容，启动时自动清理历史遗留非托管旧目录；不影响数据库历史记录与长期 Stats。
- 同桶 CAS 限制去重范围在单个 10 分钟桶内，放弃跨桶去重换取零 GC 扫描的 `O(1)` 整桶淘汰。
