//! Codex 独立压缩 V2。
//!
//! 与官方客户端 `compact_remote_v2` 一致：普通流式 `POST /responses` 请求的
//! input 末尾追加 `compaction_trigger`，读取正常 Responses SSE 的唯一
//! compaction item。宿主 codec 负责 typed IR 解码与严格的状态校验，宿主从
//! IR 向 V2 客户端输出；本模块只负责体积上限、上游错误分类和错误包装。

use stravia_protocol_contract::protocol::ir::{AiErrorKind, NativeCompactionResponse};
use stravia_vendor_common::common::model_error;
use stravia_vendor_sdk::{HttpResponse, PluginError, read_http_body};

/// compaction item 为不透明密文，整段 SSE 上限与宿主 unary 上限一致。
const MAX_COMPACTION_BODY: usize = 32 * 1024 * 1024;

/// 读取终端 Responses SSE，只接受一个完整的原生 compaction item。
/// 非成功状态由调用方的错误保留包装处理。
pub(super) fn decode(response: HttpResponse) -> Result<NativeCompactionResponse, PluginError> {
    stravia_vendor_common::ensure_native_platform();
    let bytes = read_http_body(&response, MAX_COMPACTION_BODY)?;
    stravia_vendor_sdk::codec::parse_responses_compaction_stream(&bytes).map_err(|error| {
        if error.is_protocol_violation() {
            return error.into_response_plugin_error();
        }
        if let Some(raw) = error.raw_error.as_ref()
            && let Some(classified) = classify_upstream_error(raw, &bytes)
        {
            return classified;
        }
        model_error(
            AiErrorKind::ServerError,
            format!("invalid Codex compaction response: {}", error.message),
        )
    })
}

/// 只在失败路径复用事件扫描，避免宿主裁剪后的 raw 丢失状态与 Retry-After。
fn classify_upstream_error(raw: &serde_json::Value, bytes: &[u8]) -> Option<PluginError> {
    match super::codex::scan_responses_body(bytes) {
        Err(error) => Some(error),
        Ok(_) => [Some(raw), raw.get("error"), raw.get("response")]
            .into_iter()
            .flatten()
            .find_map(|payload| crate::classify_responses_stream_error(payload, false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn usage_limit_compaction_sse_preserves_status_and_retry_after() {
        let body = json!({"type": "usage_limit_reached", "message": "limited"});
        let raw = json!({"error": body});
        for event in ["error", "response.failed"] {
            let mut frame = json!({"type": event, "status_code": 503,
                "headers": {"Retry-After": "900"}});
            if event == "error" {
                frame["error"] = body.clone();
            } else {
                frame["response"] = json!({"error": body});
            }
            for delimiter in ["\n", "\r\n"] {
                // 单帧且 EOF 前没有空行，也必须保留信封中的控制事实。
                let bytes = format!("event: {event}{delimiter}data: {frame}");
                let classified = classify_upstream_error(&raw, bytes.as_bytes()).unwrap();
                assert_eq!(classified.upstream_status, Some(503));
                assert_eq!(
                    classified.kind.model_error_kind(),
                    Some(AiErrorKind::QuotaExceeded)
                );
                assert_eq!(
                    classified.kind.retry_after(),
                    Some(Duration::from_secs(900))
                );
            }
        }
    }

    #[test]
    fn compaction_protected_reasoning_rejection_after_created_is_not_replayed() {
        let raw = json!({"error": {"code": "invalid_encrypted_content"}});
        let frame = json!({"type": "error", "error": raw["error"]});
        let bytes = format!(
            "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\nevent: error\ndata: {frame}\n\n"
        );
        let classified = classify_upstream_error(&raw, bytes.as_bytes()).unwrap();
        assert!(!matches!(
            classified.kind,
            stravia_vendor_sdk::ErrorKind::ProtectedReasoningRejected
        ));

        let first_frame = format!("event: error\ndata: {frame}\n\n");
        let classified = classify_upstream_error(&raw, first_frame.as_bytes()).unwrap();
        assert!(matches!(
            classified.kind,
            stravia_vendor_sdk::ErrorKind::ProtectedReasoningRejected
        ));
    }
}
