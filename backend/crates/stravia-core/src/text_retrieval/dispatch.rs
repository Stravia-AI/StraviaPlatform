use std::collections::HashSet;
use std::sync::Arc;

use stravia_runtime_contract::Deadline;
use stravia_runtime_contract::identifier::{new_type_id, prefix};
use stravia_worker::{WorkerControlPlane, WorkerRuntimeView, WorkerTaskHandle};
use stravia_worker_contract::{
    TaskCancelReason, TaskError, TaskErrorCode, TaskId, TaskOutcome, TaskSubmit, TextModelMetadata,
    WorkerAdminState, text_batch_limit,
};

use crate::db::models::RouteConfig;
use crate::interaction_observation::ConfirmedUsage;
use crate::model_turn::provider::{AttemptCostContext, AttemptObservation};
use crate::pricing::WorkerCostConfig;
use crate::proxy::ingress::admission::{Admission, QuotaError};
use crate::router::{
    AttemptFailureDisposition, RouteAttemptPolicy, RouteSelector, SelectedTarget,
    selected_target_key, worker_model_ready,
};

use super::{Request, Run, TextResponse, TextRetrievalError as Error, TextRetrievalService};

struct Target {
    worker_name: String,
    cost: WorkerCostConfig,
    metadata: TextModelMetadata,
}

#[derive(Default)]
struct Attempts {
    excluded: HashSet<String>,
    last_failure: Option<Error>,
    retry: Option<(RouteAttemptPolicy, SelectedTarget)>,
    frozen_space: Option<String>,
}

impl TextRetrievalService<'_> {
    async fn target(
        &self,
        route: &RouteConfig,
        selected: &SelectedTarget,
    ) -> Result<Option<Target>, Error> {
        let Some((worker_id, engine_id, model_id)) = selected.destination.as_worker() else {
            return Ok(None);
        };
        let gw = self.gateway;
        let workers = gw.storage.workers();
        let Some(worker) = workers
            .get_worker(worker_id.as_str())
            .await
            .map_err(|_| Error::internal())?
        else {
            return Ok(None);
        };
        if worker.admin_state != WorkerAdminState::Active {
            return Ok(None);
        }
        let Some(model) = workers
            .get_worker_model(worker_id.as_str(), engine_id.as_str(), model_id.as_str())
            .await
            .map_err(|_| Error::internal())?
        else {
            return Ok(None);
        };
        // 排队、快切或退避期间库存、策略、绑定和实际连接都可能变化。
        let space = gw
            .storage
            .routes()
            .text_space_id(route.id.as_str())
            .await
            .map_err(|_| Error::internal())?;
        let runtime = gw
            .worker_control_plane
            .worker_runtime_state(worker_id.as_str());
        if !worker_model_ready(route.purpose, space.as_deref(), &model, runtime.as_ref()) {
            return Ok(None);
        }
        if !gw.model_cache.load().models().iter().any(|current| {
            current.id == route.id
                && current.is_enabled
                && current.purpose == route.purpose
                && current.model_id == route.model_id
                && current
                    .targets
                    .iter()
                    .any(|target| target.enabled && target.destination == selected.destination)
        }) {
            return Ok(None);
        }
        let metadata = model.capabilities.text().ok_or_else(Error::unavailable)?;
        let cost = WorkerCostConfig::resolve(
            model
                .cost_config_json
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            worker
                .cost_config_json
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
        )
        .map_err(|_| Error::internal())?;
        Ok(Some(Target {
            worker_name: worker.name,
            cost,
            metadata,
        }))
    }

    pub(super) async fn dispatch(
        &self,
        admission: &Admission,
        route: &RouteConfig,
        request: &mut Request,
        run: &Run,
        deadline: &Deadline,
    ) -> Result<TextResponse, Error> {
        let gw = self.gateway;
        let selector = RouteSelector::new(
            gw.storage.clone(),
            gw.cache_affinity.clone(),
            gw.generation_chains.continuation_lookup(),
            gw.route_policy_state.clone(),
            gw.custom_currency.clone(),
        )
        .with_worker_runtime_view(gw.worker_control_plane.clone());
        let principal = &admission.auth.principal;
        let next = async |request: &mut Request, attempts: &mut Attempts, first: bool| {
            loop {
                let (mut policy, selected) = if let Some(retry) = attempts.retry.take() {
                    retry
                } else {
                    let mut policy = match selector
                        .select_independent_with_worker_queue(
                            &gw.model_cache,
                            &gw.rpm_admission,
                            &admission.root,
                            principal,
                            route.id.as_str(),
                            0,
                            false,
                            Some(&run.observer),
                            &attempts.excluded,
                            &HashSet::new(),
                            &run.cancellation,
                            deadline,
                        )
                        .await
                    {
                        Ok(policy) => policy,
                        Err(err) if err.code == "model_unavailable" => {
                            return Err(attempts
                                .last_failure
                                .take()
                                .unwrap_or_else(Error::unavailable));
                        }
                        Err(err) => return Err(Error::selection(err)),
                    };
                    let Some(selected) = policy.next_healthy() else {
                        return Err(attempts
                            .last_failure
                            .take()
                            .unwrap_or_else(Error::unavailable));
                    };
                    (policy, selected)
                };
                let target_key = selected_target_key(&selected);
                let Some(target) = self.target(route, &selected).await? else {
                    attempts.excluded.insert(target_key);
                    continue;
                };
                if let Some(space) = &attempts.frozen_space {
                    if space != &target.metadata.space_id {
                        attempts.excluded.insert(target_key);
                        continue;
                    }
                } else {
                    request.bind(target.metadata.space_id.clone())?;
                    attempts.frozen_space = Some(target.metadata.space_id.clone());
                }
                let limit = text_batch_limit(target.metadata.dimensions);
                if request.count > limit {
                    return Err(Error::invalid(
                        "input",
                        format!(
                            "This model accepts up to {limit} texts per batch. Split the input into smaller batches."
                        ),
                    ));
                }
                if deadline.is_exceeded() {
                    return Err(Error::timeout());
                }
                match gw.rpm_admission.reserve_worker_send(&selected.destination) {
                    Ok(mut reservation) => {
                        #[cfg(feature = "test-support")]
                        gw.rpm_admission
                            .pause_text_at(crate::rpm::runtime::TextAdmissionPoint::Reserved)
                            .await;
                        // 首派在事务提交前先竞争一次，输家回滚后重选；受理后不再扣实例。
                        if !first
                            || admission
                                .admit_first_dispatch(gw, || {
                                    !deadline.is_exceeded()
                                        && !run.cancellation.is_cancelled()
                                        && reservation.confirm()
                                })
                                .await
                                .map_err(|error| {
                                    run.observer.mark_rejected_before_target();
                                    match error {
                                        QuotaError::Access(error) => Error::from(error),
                                        QuotaError::Window(error) => Error::window(error),
                                    }
                                })?
                        {
                            return Ok((policy, selected, target_key, target, reservation));
                        }
                    }
                    // 选路与预留之间失去最后一席，按根预算等待或快切，不永久排除健康目标。
                    Err(crate::rpm::AdmissionError::Busy) => (),
                    Err(error) => {
                        attempts.last_failure = Some(Error::selection(error.model_error()));
                        attempts.excluded.insert(target_key);
                    }
                }
                policy.release_unsent_exception();
            }
        };
        let mut attempts = Attempts::default();
        // 仅受理前的本地校验拒绝和目标 RPM 耗尽标为拒绝。队满或受理后耗尽均为失败。
        let mut ready = next(request, &mut attempts, true)
            .await
            .inspect_err(|error| {
                if matches!(error.status_code, 400 | 413 | 422)
                    || error.code == "target_rpm_exceeded"
                {
                    run.observer.mark_rejected_before_target();
                }
            })?;
        loop {
            let (mut policy, selected, target_key, target, reservation) = ready;
            let (worker, engine, model) = selected
                .destination
                .as_worker()
                .expect("validated worker target");
            let worker_id = worker.as_str();
            #[cfg(feature = "test-support")]
            gw.rpm_admission
                .pause_text_at(crate::rpm::runtime::TextAdmissionPoint::BeforeSend)
                .await;
            let submit = TaskSubmit {
                task_id: TaskId::new(new_type_id(prefix::TSK)),
                engine_id: engine.as_str().into(),
                model_id: model.as_str().into(),
                timeout_ms: deadline.remaining().as_millis().max(1) as u64,
                transfer_grants: Default::default(),
                stream_id: None,
                payload: request.payload.clone(),
            };
            let Some(submitted) = reservation
                .submit(
                    gw.worker_control_plane.submit_task(worker_id, submit),
                    &run.cancellation,
                    deadline,
                )
                .await
            else {
                // 已受理但未发送：不退款、不记节点失败；释放槽位再等或快切，沿用根预算。
                policy.release_unsent_exception();
                drop(policy);
                ready = next(request, &mut attempts, false).await?;
                continue;
            };
            let attempt = AttemptObservation::new_worker(
                Some(run.observer.clone()),
                run.turn_id.clone(),
                target_key.clone(),
                worker_id.to_owned(),
                target.worker_name,
                engine.as_str().to_owned(),
                model.as_str().to_owned(),
                format!(
                    "worker_{}",
                    route.purpose.expect("validated route").as_str()
                ),
                format!("worker://{worker_id}"),
                AttemptCostContext {
                    pricing: None,
                    cost_basis: target.cost.cost_basis(),
                    worker_cost: Some(target.cost),
                    billing: route.billing.clone(),
                    billable: true,
                    currency: gw.custom_currency_snapshot(),
                    route_purpose: route.purpose,
                },
            );
            let outcome = execute_task(
                &gw.worker_control_plane,
                worker_id,
                submitted.map_err(|error| error.to_task_error()),
                &attempt,
                deadline,
            )
            .await
            .and_then(|outcome| TextResponse::checked(request, &target.metadata, outcome));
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
                    attempt.finish("completed", Some(200), None, None, None);
                    policy
                        .state()
                        .record_success(policy.context(), &target_key, policy.current_epoch())
                        .await;
                    policy.accept_current();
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
                    let retry = match policy.record_worker_failure(
                        &selected,
                        &task_err,
                        false,
                        policy.state().now_ms(),
                        rand::random(),
                    ) {
                        AttemptFailureDisposition::Stop => return Err(err),
                        AttemptFailureDisposition::TryNextTarget => false,
                        AttemptFailureDisposition::RetrySame { delay } => {
                            tokio::time::sleep(delay).await;
                            policy.retry_current()
                        }
                    };
                    if retry {
                        attempts.retry = Some((policy, selected));
                    } else {
                        drop(policy);
                        attempts.excluded.insert(target_key);
                    }
                    attempts.last_failure = Some(err);
                }
            }
            ready = next(request, &mut attempts, false).await?;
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
