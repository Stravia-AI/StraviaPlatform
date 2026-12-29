use std::sync::Arc;

use stravia_runtime_contract::Deadline;
use stravia_runtime_contract::identifier::{new_type_id, prefix};
use stravia_worker::{WorkerControlPlane, WorkerTaskHandle};
use stravia_worker_contract::{
    TaskCancelReason, TaskError, TaskErrorCode, TaskId, TaskOutcome, TaskSubmit, text_batch_limit,
};

use crate::db::models::RouteConfig;
use crate::interaction_observation::ConfirmedUsage;
use crate::model_turn::provider::AttemptObservation;
use crate::proxy::ingress::admission::{Admission, QuotaError};
use crate::router::worker::WorkerDispatch;

use super::{Request, Run, TextResponse, TextRetrievalError as Error, TextRetrievalService};

impl TextRetrievalService<'_> {
    pub(super) async fn dispatch(
        &self,
        admission: &Admission,
        route: &RouteConfig,
        request: &mut Request,
        run: &Run,
        deadline: &Deadline,
    ) -> Result<TextResponse, Error> {
        let gw = self.gateway;
        let mut dispatch = WorkerDispatch::new(
            gw,
            route,
            &admission.auth.principal,
            &admission.root,
            Some(run.observer.clone()),
            run.turn_id.clone(),
            run.cancellation.clone(),
            deadline.clone(),
            Error::selection,
        );
        let mut frozen_space = None;
        let mut first = true;
        loop {
            let ready = dispatch.next(first.then_some((admission, |error| match error {
                QuotaError::Access(error) => Error::from(error),
                QuotaError::Window(error) => Error::window(error),
            })), |model| {
                let metadata = model.capabilities.text().ok_or_else(Error::unavailable)?;
                if let Some(space) = &frozen_space {
                    if space != &metadata.space_id {
                        return Ok(None);
                    }
                } else {
                    request.bind(metadata.space_id.clone())?;
                    frozen_space = Some(metadata.space_id.clone());
                }
                let limit = text_batch_limit(metadata.dimensions);
                if request.count > limit {
                    return Err(Error::invalid(
                        "input",
                        format!(
                            "This model accepts up to {limit} texts per batch. Split the input into smaller batches."
                        ),
                    ));
                }
                Ok(Some(metadata))
            })
            .await
            .inspect_err(|error| {
                if first && (matches!(error.status_code, 400 | 413 | 422)
                    || error.code == "target_rpm_exceeded")
                {
                    run.observer.mark_rejected_before_target();
                }
            })?;
            first = false;
            let worker_id = ready.model.worker_id.as_str();
            #[cfg(feature = "test-support")]
            gw.rpm_admission
                .pause_text_at(crate::rpm::runtime::TextAdmissionPoint::BeforeSend)
                .await;
            let submit = TaskSubmit {
                task_id: TaskId::new(new_type_id(prefix::TSK)),
                engine_id: ready.model.engine_id.as_str().into(),
                model_id: ready.model.model_id.as_str().into(),
                timeout_ms: deadline.remaining().as_millis().max(1) as u64,
                transfer_grants: Default::default(),
                stream_id: None,
                payload: request.payload.clone(),
            };
            let Some(submitted) = ready
                .send
                .submit(worker_id, submit, &run.cancellation, deadline)
                .await
            else {
                ready.attempt.unsent();
                continue;
            };
            let attempt = dispatch.observe(
                &ready.attempt,
                &ready.model,
                ready.observation,
                &format!(
                    "worker_{}",
                    route.purpose.expect("validated route").as_str()
                ),
            );
            let outcome = execute_task(
                &gw.worker_control_plane,
                worker_id,
                submitted,
                &attempt,
                deadline,
            )
            .await
            .and_then(|outcome| TextResponse::checked(request, &ready.validated, outcome));
            match outcome {
                Ok(response) => {
                    // 文本检索没有生成、推理或缓存 token；输入量只采信节点实际分词结果。
                    attempt.confirm_confirmed_usage(ConfirmedUsage {
                        input_tokens: Some(response.input_tokens()),
                        output_tokens: Some(0),
                        cache_read_tokens: Some(0),
                        cache_write_tokens: Some(0),
                        reasoning_tokens: Some(0),
                        ..Default::default()
                    });
                    let settlement = attempt.complete(Some(200), None).await;
                    ready.attempt.success().await;
                    settlement.map_err(|_| Error::internal())?;
                    return Ok(response);
                }
                Err(task_err) => {
                    let err = Error::worker(&task_err);
                    attempt.finish(
                        err.status(),
                        Some(err.status_code),
                        Some(err.code.to_owned()),
                        None,
                        None,
                    );
                    dispatch.failed(ready.attempt, &task_err, err).await?;
                }
            }
        }
    }
}

async fn execute_task(
    registry: &Arc<WorkerControlPlane>,
    worker_id: &str,
    submitted: Result<WorkerTaskHandle, TaskError>,
    attempt: &AttemptObservation,
    deadline: &Deadline,
) -> Result<TaskOutcome, TaskError> {
    let handle = submitted?;
    let mut guard = ActiveTask {
        registry,
        worker_id,
        task_id: Some(handle.task_id),
        attempt,
        deadline,
    };
    let result = handle.finished.await;
    guard.task_id = None;
    result.map_err(|_| {
        TaskError::new(
            TaskErrorCode::ExecutionFailed,
            "Worker result channel closed",
        )
    })
}

// HTTP 断连会直接丢弃整个 handler future，不能指望 future 内的 select! 再被轮询。
struct ActiveTask<'a> {
    registry: &'a Arc<WorkerControlPlane>,
    worker_id: &'a str,
    task_id: Option<TaskId>,
    attempt: &'a AttemptObservation,
    deadline: &'a Deadline,
}

impl Drop for ActiveTask<'_> {
    fn drop(&mut self) {
        let Some(task_id) = self.task_id.take() else {
            return;
        };
        let registry = Arc::clone(self.registry);
        let worker_id = self.worker_id.to_owned();
        let reason = if self.deadline.is_exceeded() {
            self.attempt.finish(
                "failed",
                Some(504),
                Some("deadline_exceeded".into()),
                None,
                None,
            );
            TaskCancelReason::ExecutionTimeout
        } else {
            self.attempt.finish(
                "cancelled",
                Some(499),
                Some("caller_disconnected".into()),
                None,
                None,
            );
            TaskCancelReason::CallerDisconnected
        };
        tokio::spawn(async move {
            if registry
                .cancel_task(&worker_id, &task_id, reason)
                .await
                .is_err()
            {
                tracing::warn!(%worker_id, %task_id, ?reason, "Could not send text task cancellation");
            }
        });
    }
}
