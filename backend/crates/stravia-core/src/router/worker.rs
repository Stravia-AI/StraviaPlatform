//! Worker 的一次请求共用根预算。能力层仅验证模型、构造任务和决定输出提交点。
use super::{
    FailureAction, RouteAttemptPolicy, RouteSelector, SelectedTarget, selected_target_key,
    worker_model_ready,
};
use crate::{
    Gateway,
    db::models::{RouteConfig, RoutePurpose},
    interaction_observation::RunObserver,
    model_turn::provider::{AttemptCostContext, AttemptObservation},
    pricing::WorkerCostConfig,
    proxy::ingress::admission::{Admission, QuotaError},
    rpm::{RootRequest, runtime::WorkerReservation},
};
use std::{collections::HashSet, time::Duration};
use stravia_runtime_contract::{
    CancellationToken, Deadline, Principal, model_turn::ModelTurnError,
};
use stravia_worker::{WorkerTaskHandle, types::WorkerModelRecord};
use stravia_worker_contract::{TaskError, TaskSubmit, WorkerAdminState};

type FirstAdmission<'a, E> = (&'a Admission, fn(QuotaError) -> E);

pub(crate) struct WorkerDispatch<'a, E> {
    gw: &'a Gateway,
    route: &'a RouteConfig,
    principal: &'a Principal,
    root: RootRequest,
    observer: Option<RunObserver>,
    turn_id: String,
    cancellation: CancellationToken,
    deadline: Deadline,
    selector: RouteSelector,
    excluded: HashSet<String>,
    retry: Option<WorkerAttempt>,
    last_failure: Option<E>,
    non_worker: bool,
    map_error: fn(ModelTurnError) -> E,
}

pub(crate) struct WorkerAttempt {
    policy: RouteAttemptPolicy,
    selected: SelectedTarget,
    key: String,
    started: tokio::time::Instant,
}

impl WorkerAttempt {
    pub(crate) async fn success(mut self) {
        self.policy.state().record_first_token(
            &self.key,
            self.policy.current_epoch(),
            self.started.elapsed().as_millis() as i64,
        );
        self.policy
            .state()
            .finish_success(
                self.policy.context(),
                &self.key,
                self.policy.current_epoch(),
            )
            .await;
        self.policy.accept_current();
    }
    pub(crate) fn committed_failure(mut self, error: &TaskError) {
        self.policy
            .record_worker_failure(&self.selected, error, true);
    }
    pub(crate) fn unsent(mut self) {
        self.policy.release_unsent_exception();
    }
}

pub(crate) struct WorkerSend<'a> {
    reservation: WorkerReservation<'a>,
    gw: &'a Gateway,
}
impl WorkerSend<'_> {
    pub(crate) async fn submit(
        self,
        worker_id: &str,
        submit: TaskSubmit,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Option<Result<WorkerTaskHandle, TaskError>> {
        self.reservation
            .submit(
                self.gw.worker_control_plane.submit_task(worker_id, submit),
                cancellation,
                deadline,
            )
            .await
            .map(|r| r.map_err(|e| e.to_task_error()))
    }
}

pub(crate) struct WorkerReady<'a, T> {
    pub attempt: WorkerAttempt,
    pub send: WorkerSend<'a>,
    pub model: WorkerModelRecord,
    pub validated: T,
    pub observation: WorkerObservation,
}
pub(crate) struct WorkerObservation {
    worker_name: String,
    cost: WorkerCostConfig,
}

impl<'a, E> WorkerDispatch<'a, E> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        gw: &'a Gateway,
        route: &'a RouteConfig,
        principal: &'a Principal,
        root: &'a RootRequest,
        observer: Option<RunObserver>,
        turn_id: String,
        cancellation: CancellationToken,
        deadline: Deadline,
        map_error: fn(ModelTurnError) -> E,
    ) -> Self {
        let selector = RouteSelector::new(
            gw.storage.clone(),
            gw.cache_affinity.clone(),
            gw.generation_chains.continuation_lookup(),
            gw.rpm_admission.policy.clone(),
            gw.custom_currency.clone(),
        )
        .with_worker_runtime_view(gw.worker_control_plane.clone());
        Self {
            gw,
            route,
            principal,
            root: root.for_admission(),
            observer,
            turn_id,
            cancellation,
            deadline,
            selector,
            excluded: HashSet::new(),
            retry: None,
            last_failure: None,
            non_worker: false,
            map_error,
        }
    }

    #[cfg(test)]
    pub(super) fn with_runtime(
        mut self,
        runtime: std::sync::Arc<dyn stravia_worker::WorkerRuntimeView>,
    ) -> Self {
        self.selector = self.selector.with_worker_runtime_view(runtime);
        self
    }

    fn exhausted(&mut self, err: ModelTurnError) -> E {
        if matches!(err.code.as_str(), "cancelled" | "deadline_exceeded") {
            return (self.map_error)(err);
        }
        if self.route.purpose == Some(RoutePurpose::AudioSpeech) && self.non_worker {
            return (self.map_error)(ModelTurnError::new(
                "unsupported_parameter",
                "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
            ));
        }
        if (self.route.purpose == Some(RoutePurpose::AudioTranscription)
            || matches!(
                err.code.as_str(),
                "model_unavailable" | "no_eligible_target"
            ))
            && let Some(last) = self.last_failure.take()
        {
            return last;
        }
        (self.map_error)(err)
    }

    async fn load(
        &self,
        selected: &SelectedTarget,
    ) -> anyhow::Result<Option<(String, WorkerModelRecord, WorkerCostConfig)>> {
        let (id, engine, model_id) = selected.destination.as_worker().expect("worker target");
        let gw = self.gw;
        let workers = gw.storage.workers();
        let Some(worker) = workers.get_worker(id.as_str()).await? else {
            return Ok(None);
        };
        if worker.admin_state != WorkerAdminState::Active {
            return Ok(None);
        }
        let Some(mut model) = workers
            .get_worker_model(id.as_str(), engine.as_str(), model_id.as_str())
            .await?
        else {
            return Ok(None);
        };
        let route = self.route;
        let space = if route.purpose.is_some_and(RoutePurpose::is_text_retrieval) {
            gw.storage.routes().text_space_id(route.id.as_str()).await?
        } else {
            None
        };
        let runtime = self.selector.worker_runtime(id.as_str());
        if !worker_model_ready(route.purpose, space.as_deref(), &model, runtime.as_ref())
            || !gw
                .model_cache
                .load()
                .get_by_id(route.id.as_str())
                .is_some_and(|r| {
                    r.is_enabled
                        && r.purpose == route.purpose
                        && r.model_id == route.model_id
                        && r.targets
                            .iter()
                            .any(|t| t.enabled && t.destination == selected.destination)
                })
        {
            return Ok(None);
        }
        if route.purpose == Some(RoutePurpose::AudioSpeech)
            && let Some(live) = runtime.as_ref().and_then(|s| {
                s.models.iter().find(|m| {
                    m.engine_id.as_str() == model.engine_id && m.model_id.as_str() == model.model_id
                })
            })
        {
            model.capabilities = live.capabilities.clone();
        }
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
        .map_err(|_| anyhow::anyhow!("invalid worker cost configuration"))?;
        Ok(Some((worker.name, model, cost)))
    }

    /// 校验先于 RPM 和实例窗口；仅文本首派需要在预留内提交实例事务。
    pub(crate) async fn next<T>(
        &mut self,
        first_admission: Option<FirstAdmission<'_, E>>,
        mut validate: impl FnMut(&WorkerModelRecord) -> Result<Option<T>, E>,
    ) -> Result<WorkerReady<'a, T>, E> {
        let gw = self.gw;
        loop {
            let mut attempt = if let Some(retry) = self.retry.take() {
                retry
            } else {
                let mut policy = self
                    .selector
                    .select_independent_with_worker_queue(
                        &gw.model_cache,
                        &gw.rpm_admission,
                        &self.root,
                        self.principal,
                        self.route.id.as_str(),
                        0,
                        false,
                        self.observer.as_ref(),
                        &self.excluded,
                        &HashSet::new(),
                        &self.cancellation,
                        &self.deadline,
                    )
                    .await
                    .map_err(|e| self.exhausted(e))?;
                let Some(selected) = policy.next_healthy() else {
                    return Err(self.exhausted(ModelTurnError::new(
                        "no_eligible_target",
                        "No eligible worker target available",
                    )));
                };
                let key = selected_target_key(&selected);
                if selected.destination.as_worker().is_none() {
                    self.non_worker = true;
                    self.excluded.insert(key);
                    policy.release_unsent_exception();
                    continue;
                }
                WorkerAttempt {
                    started: tokio::time::Instant::now(),
                    policy,
                    selected,
                    key,
                }
            };
            attempt.started = tokio::time::Instant::now();
            let Some((worker_name, model, cost)) =
                self.load(&attempt.selected).await.map_err(|e| {
                    tracing::warn!(error=%e,"worker target lookup failed");
                    (self.map_error)(ModelTurnError::new(
                        "internal_error",
                        "Failed to load worker target",
                    ))
                })?
            else {
                self.excluded.insert(attempt.key.clone());
                attempt.unsent();
                continue;
            };
            let Some(validated) = validate(&model)? else {
                self.excluded.insert(attempt.key.clone());
                attempt.unsent();
                continue;
            };
            if self.deadline.is_exceeded() || self.cancellation.is_cancelled() {
                attempt.unsent();
                return Err((self.map_error)(interrupted(&self.cancellation)));
            }
            match gw
                .rpm_admission
                .reserve_worker_send(&attempt.selected.destination)
            {
                Ok(mut reservation) => {
                    #[cfg(feature = "test-support")]
                    if self
                        .route
                        .purpose
                        .is_some_and(RoutePurpose::is_text_retrieval)
                    {
                        gw.rpm_admission
                            .pause_text_at(crate::rpm::runtime::TextAdmissionPoint::Reserved)
                            .await;
                    }
                    if let Some((admission, quota_error)) = first_admission
                        && !admission
                            .admit_first_dispatch(gw, || {
                                !self.deadline.is_exceeded()
                                    && !self.cancellation.is_cancelled()
                                    && reservation.confirm()
                            })
                            .await
                            .map_err(|err| {
                                if let Some(obs) = &self.observer {
                                    obs.mark_rejected_before_target();
                                }
                                quota_error(err)
                            })?
                    {
                        attempt.unsent();
                        continue;
                    }
                    self.root.finish_admission();
                    return Ok(WorkerReady {
                        attempt,
                        send: WorkerSend { gw, reservation },
                        model,
                        validated,
                        observation: WorkerObservation { worker_name, cost },
                    });
                }
                Err(crate::rpm::AdmissionError::Busy(_)) => (),
                Err(error) => {
                    self.last_failure = Some((self.map_error)(error.model_error()));
                    self.excluded.insert(attempt.key.clone());
                }
            }
            attempt.policy.release_unsent_exception();
        }
    }

    pub(crate) fn observe(
        &self,
        attempt: &WorkerAttempt,
        model: &WorkerModelRecord,
        ready: WorkerObservation,
        protocol: &str,
    ) -> AttemptObservation {
        let url = if self.route.purpose == Some(RoutePurpose::AudioTranscription) {
            format!(
                "worker://{}/{}/{}",
                model.worker_id, model.engine_id, model.model_id
            )
        } else {
            format!("worker://{}", model.worker_id)
        };
        AttemptObservation::new_worker(
            self.observer.clone(),
            self.turn_id.clone(),
            attempt.key.clone(),
            model.worker_id.clone(),
            ready.worker_name,
            model.engine_id.clone(),
            model.model_id.clone(),
            protocol.to_owned(),
            url,
            AttemptCostContext {
                pricing: None,
                cost_basis: ready.cost.cost_basis(),
                worker_cost: Some(ready.cost),
                billing: self.route.billing.clone(),
                billable: true,
                currency: self.gw.custom_currency_snapshot(),
                route_purpose: self.route.purpose,
            },
        )
    }

    pub(crate) async fn failed(
        &mut self,
        mut attempt: WorkerAttempt,
        error: &TaskError,
        mapped: E,
    ) -> Result<(), E> {
        match attempt
            .policy
            .record_worker_failure(&attempt.selected, error, false)
        {
            FailureAction::Stop => return Err(mapped),
            FailureAction::TryNextTarget => {
                self.excluded.insert(attempt.key);
            }
            FailureAction::RetrySame { delay } => {
                wait_retry_backoff(delay, &self.cancellation, &self.deadline)
                    .await
                    .map_err(self.map_error)?;
                // 退避期间其他请求可能已开启新一轮冷却；只复查代次，不再申请冷却例外。
                if attempt.policy.state().permits_send(
                    &attempt.key,
                    attempt.policy.current_epoch(),
                    false,
                ) {
                    self.retry = Some(attempt);
                } else {
                    self.excluded.insert(attempt.key);
                }
            }
        }
        if self.route.purpose != Some(RoutePurpose::AudioSpeech) {
            self.last_failure = Some(mapped);
        }
        Ok(())
    }
}

fn interrupted(cancellation: &CancellationToken) -> ModelTurnError {
    if cancellation.is_cancelled() {
        ModelTurnError::new("cancelled", "Request cancelled")
    } else {
        ModelTurnError::new("deadline_exceeded", "Request deadline exceeded")
    }
}

async fn wait_retry_backoff(
    delay: Duration,
    cancellation: &CancellationToken,
    deadline: &Deadline,
) -> Result<(), ModelTurnError> {
    tokio::select! { biased;
        _ = cancellation.cancelled() => Err(interrupted(cancellation)),
        () = deadline.wait() => Err(interrupted(cancellation)),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn wait_retry_backoff_exits_immediately_on_cancellation_and_deadline() {
        let retry = Duration::from_secs(30);
        let cancel = CancellationToken::new();
        let deadline = Deadline::fixed_after(Duration::from_secs(60));
        cancel.cancel();
        let started = tokio::time::Instant::now();
        let err = wait_retry_backoff(retry, &cancel, &deadline)
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(err.code, "cancelled");
        let short_deadline = Deadline::fixed_after(Duration::from_millis(10));
        let err = wait_retry_backoff(retry, &CancellationToken::new(), &short_deadline)
            .await
            .unwrap_err();
        assert_eq!(short_deadline.remaining(), Duration::ZERO);
        assert!(started.elapsed() < retry);
        assert_eq!(err.code, "deadline_exceeded");
    }
}
