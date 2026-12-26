//! 模型发现和额度采样共用的安全诊断。
use stravia_core::flight_recorder::{ErrorCause, OperationSink, PlatformOpHandle, redaction};
use stravia_vendor_runtime::RuntimeError;

pub(crate) fn span(op: &PlatformOpHandle, provider_id: &str) -> tracing::Span {
    tracing::info_span!(target: "stravia::vendor", "provider_probe", op_id = op.op_id(), provider_id)
}

pub(crate) fn record_failure(op: &PlatformOpHandle, error: &anyhow::Error) -> Option<u16> {
    let runtime = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RuntimeError>())?;
    let status = runtime.upstream_status();
    if let Some(text) = runtime
        .diagnostic_message()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        // 先对完整文本脱敏，再限制诊断长度，避免切断待识别的凭据。
        let message = redaction::scrub_diagnostic_text(text)
            .chars()
            .take(1024)
            .collect();
        op.record_error_cause(ErrorCause {
            layer: "vendor".into(),
            component: "provider_probe".into(),
            plugin_id: None,
            plugin_digest: None,
            code: "vendor_operation_failed".into(),
            kind: "diagnostic".into(),
            retryable: false,
            http_status: status,
            upstream_code: None,
            message,
        });
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_vendor_sdk::ErrorKind;

    #[tokio::test]
    async fn probe_diagnostic_scrubs_before_bounding_and_keeps_public_summary_static() {
        use stravia_core::flight_recorder::FlightRecorderEngine;
        let dir = tempfile::tempdir().unwrap();
        let engine = FlightRecorderEngine::new(dir.path().to_owned(), 7).unwrap();
        let op = PlatformOpHandle::start(engine.clone(), "provider_model_sync", None, None, 7);
        let error = anyhow::Error::new(RuntimeError::from_guest(
            ErrorKind::upstream_unknown(),
            format!(
                "bad gateway https://example.test/?opaque=private-value {}",
                "文".repeat(2000)
            ),
            Some(502),
        ))
        .context("discovery");
        let status = record_failure(&op, &error);
        op.finish_error(
            "provider_model_sync_failed",
            format!("{error:#}"),
            status,
            true,
        )
        .await;
        let detail = engine.get_platform_error(op.op_id()).unwrap();
        assert_eq!(detail.summary.http_status, Some(502));
        assert!(!detail.summary.message.unwrap().contains("bad gateway"));
        let cause = detail
            .error_chain
            .iter()
            .find(|cause| cause.message.contains("bad gateway"))
            .unwrap();
        assert!(!cause.message.contains("private-value"));
        assert!(cause.message.chars().count() <= 1024);
    }
}
