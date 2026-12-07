//! 通用操作采集接口（`OperationSink`）：
//! 将 `VendorNetwork` 与全平台操作的诊断依赖从推理专用的 `RunObserver` 解耦，
//! 使推理与 OAuth / 模型同步 / 连接检查 / 额度读取 / 插件生命周期 / MCP 共享同一采集底座。

use crate::interaction_observation::WirePayload;

use super::checkpoints::{DecisionCheckpoint, ErrorCause};
use super::frame::{RawTraceEvent, WireHeaders};

/// 通用诊断采集接口：推理（`RunObserver`）与平台操作（`PlatformOpHandle`）均实现本接口。
pub(crate) trait OperationSink: Send + Sync {
    /// 记录一次线级应用协议收发事件（零阻塞入队）。
    fn record_wire(&self, event: OperationWireEvent);

    /// 记录一条白盒管线检查点（可携带模型轮次与尝试 ID 以便与线缆事件关联）。
    fn record_checkpoint(
        &self,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    );

    /// 记录结构化错误因果链节点。
    fn record_error_cause(&self, cause: ErrorCause);

    /// 标记已实际触发上游出站发送（推理域用于区分 Rejected vs Failed）。
    fn mark_upstream_started(&self) {}

    /// 注册当前操作中的运行时敏感明文（供推理观测侧同步保护）。
    fn protect_secrets(&self, _secrets: &[&str]) {}
}

/// 传给 `OperationSink::record_wire` 的零拷贝轻量事件。
#[derive(Debug, Clone)]
pub(crate) struct OperationWireEvent {
    pub model_turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub direction: String,
    pub transport: String,
    pub protocol: String,
    pub message_type: String,
    pub status_code: Option<u16>,
    pub url: Option<String>,
    pub headers: WireHeaders,
    pub payload_encoding: &'static str,
    pub payload: WirePayload,
}

impl OperationWireEvent {
    pub(crate) fn into_raw(
        self,
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        rejection_id: Option<String>,
    ) -> RawTraceEvent {
        RawTraceEvent::Wire {
            sequence,
            recorded_at,
            run_id,
            rejection_id,
            model_turn_id: self.model_turn_id,
            attempt_id: self.attempt_id,
            direction: self.direction,
            transport: self.transport,
            protocol: self.protocol,
            message_type: self.message_type,
            status_code: self.status_code,
            url: self.url,
            headers: self.headers,
            payload_encoding: self.payload_encoding,
            payload: self.payload,
            redactions: Vec::new(),
        }
    }
}
