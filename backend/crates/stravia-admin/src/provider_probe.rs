//! 模型发现和后台额度采样共用的只读上游检查。重试不跨越调用方的预算或发布围栏。
use std::time::Duration;

use stravia_core::flight_recorder::{ErrorCause, OperationSink, PlatformOpHandle, redaction};
use stravia_core::plugin::VendorCallContext;
use stravia_core::plugin::execution::TransientProbeFailure;
use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::ErrorKind;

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

fn transient(error: &anyhow::Error) -> bool {
    // 仅信任宿主 HTTP 发送失败标记，不猜测插件文案或泛化到无状态码的业务错误。
    let Some(
        runtime @ RuntimeError::Plugin {
            kind: ErrorKind::Upstream(_),
            upstream_status: None,
            ..
        },
    ) = error.downcast_ref::<RuntimeError>()
    else {
        return false;
    };
    error.is::<TransientProbeFailure>()
        && runtime.model_error_kind() == Some(AiErrorKind::ServiceUnavailable)
        && runtime.retry_after().is_none()
}

/// 分页共用一次机会；预算不足时保留第一次失败而非用超时覆盖根因。
#[derive(Default)]
pub(crate) struct ProbeRetry {
    used: bool,
}

impl ProbeRetry {
    pub(crate) async fn run<T, Fut: Future<Output = anyhow::Result<T>>>(
        &mut self,
        context: &VendorCallContext,
        mut attempt: impl FnMut() -> Fut,
    ) -> anyhow::Result<T> {
        let error = match attempt().await {
            Err(error) if !self.used && transient(&error) => error,
            result => return result,
        };
        let delay = Duration::from_millis(rand::random_range(2000..=5000));
        if context.deadline.remaining() <= delay {
            return Err(error);
        }
        self.used = true;
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
            () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
            () = tokio::time::sleep(delay) => {}
        }
        attempt().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::{CancellationToken, Deadline};

    fn transport(status: Option<u16>) -> anyhow::Error {
        let kind = ErrorKind::upstream(Some(AiErrorKind::ServiceUnavailable), None);
        anyhow::Error::new(RuntimeError::from_guest(kind, "transport".into(), status))
            .context(TransientProbeFailure("transport".into()))
    }

    #[tokio::test(start_paused = true)]
    async fn probe_retry_is_once_per_inventory_and_excludes_responses_and_local_failures() {
        let context = VendorCallContext::new(
            CancellationToken::new(),
            Deadline::fixed_after(Duration::from_secs(60)),
        );
        let mut retry = ProbeRetry::default();
        let mut calls = 0;
        for _ in 0..2 {
            retry
                .run(&context, || {
                    calls += 1;
                    std::future::ready(Err::<(), _>(transport(None)))
                })
                .await
                .unwrap_err();
        }
        assert_eq!(calls, 3);
        for error in [
            transport(Some(401)),
            transport(Some(429)),
            transport(Some(503)),
            RuntimeError::Cancelled.into(),
            RuntimeError::DeadlineExceeded.into(),
            RuntimeError::from_guest(ErrorKind::Auth, String::new(), None).into(),
            RuntimeError::from_guest(
                ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
                String::new(),
                None,
            )
            .into(),
            RuntimeError::from_guest(
                ErrorKind::upstream_account_hold(stravia_vendor_sdk::AccountHoldSignal::new(
                    stravia_vendor_sdk::AccountHoldReason::AccountSuspended,
                )),
                String::new(),
                None,
            )
            .into(),
            RuntimeError::from_guest(ErrorKind::upstream_unknown(), String::new(), None).into(),
        ] {
            let mut first = Some(error);
            ProbeRetry::default()
                .run(&context, || {
                    std::future::ready(Err::<(), _>(first.take().expect("must not retry")))
                })
                .await
                .unwrap_err();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn probe_retry_respects_cancellation_and_short_budget() {
        for cancelled in [false, true] {
            let context = VendorCallContext::new(
                CancellationToken::new(),
                Deadline::fixed_after(Duration::from_secs(if cancelled { 30 } else { 1 })),
            );
            let mut calls = 0;
            let error = ProbeRetry::default()
                .run(&context, || {
                    calls += 1;
                    if cancelled {
                        context.cancellation.cancel();
                    }
                    std::future::ready(Err::<(), _>(transport(None)))
                })
                .await
                .unwrap_err();
            assert_eq!(calls, 1);
            assert_eq!(
                matches!(
                    error.downcast_ref::<RuntimeError>(),
                    Some(RuntimeError::Cancelled)
                ),
                cancelled
            );
        }
    }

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
