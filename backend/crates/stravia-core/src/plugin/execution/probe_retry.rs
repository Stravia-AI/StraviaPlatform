//! 后台只读检查的瞬断预算。一次检查的全部分页和 OAuth 恢复前后共用同一份。
use std::time::Duration;

use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::ErrorKind;

use super::{TransientProbeFailure, VendorCallContext};

const MIN_RETRY_HEADROOM: Duration = Duration::from_secs(1);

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

#[derive(Default)]
pub struct ProbeRetry {
    available: bool,
}

impl ProbeRetry {
    pub fn new(available: bool) -> Self {
        Self { available }
    }

    pub(super) async fn run<T, Fut: Future<Output = anyhow::Result<T>>>(
        &mut self,
        context: &VendorCallContext,
        mut attempt: impl FnMut() -> Fut,
    ) -> anyhow::Result<T> {
        let error = match attempt().await {
            Err(error) if self.available && transient(&error) => error,
            result => return result,
        };
        if context.cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled.into());
        }
        let delay = Duration::from_millis(rand::random_range(2000..=5000));
        if context.deadline.remaining() < delay + MIN_RETRY_HEADROOM {
            return Err(error);
        }
        self.available = false;
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
            () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
            () = tokio::time::sleep(delay) => {}
        }
        if context.deadline.remaining() < MIN_RETRY_HEADROOM {
            return Err(error);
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
        let mut retry = ProbeRetry::new(true);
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
            ProbeRetry::new(true)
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
                Deadline::fixed_after(Duration::from_millis(if cancelled { 1 } else { 2100 })),
            );
            let mut calls = 0;
            let error = ProbeRetry::new(true)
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
            if cancelled {
                assert!(matches!(
                    error.downcast_ref::<RuntimeError>(),
                    Some(RuntimeError::Cancelled)
                ));
            } else {
                assert!(error.is::<TransientProbeFailure>());
            }
        }
    }
}
