use super::history::{Receipts, wire_id};
use super::*;
use crate::{
    StartedMarkerDelivery,
    hook::InferenceRun,
    interaction_observation::{RunEvent, RunObserver},
    tool_execution::{ExecutionSource, scope_execution},
};
use std::time::Instant;
use stravia_runtime_contract::{hook::HookControl, protocol::ir::ToolCall};

/// 请求取消、回执拒绝与标记存储失败有不同的重试和 HTTP 语义。
#[derive(Debug)]
pub(crate) enum CompositionError {
    Cancelled,
    Invalid(&'static str),
    Marker(crate::history_marker::HistoryMarkerError),
    Admission(crate::instance_window::WindowError),
}

impl From<crate::history_marker::HistoryMarkerError> for CompositionError {
    fn from(error: crate::history_marker::HistoryMarkerError) -> Self {
        Self::Marker(error)
    }
}

struct Lifetime {
    id: String,
    cancellation: CancellationToken,
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        self.cancellation.cancel();
        ACTIVE.lock().remove(&self.id);
    }
}

/// 仅内存持有原任务接收端。运行结束、取消或重启后没有从记录重建调用的路径。
pub(crate) struct Driver {
    lifetime: Lifetime,
    parent: Parent,
    view: Arc<RwLock<Arc<View>>>,
    receiver: mpsc::Receiver<Work>,
    work: Option<Work>,
    pending: Vec<Pending>,
    deferred: std::collections::VecDeque<stravia_runtime_contract::hook::PlatformToolCall>,
    deferred_bytes: usize,
    execution: Option<StartedMarkerDelivery>,
}

struct Parent {
    id: ToolId,
    loader: Option<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
}

impl Parent {
    async fn authorized(&self, gateway: &Gateway, plan: &Plan) -> bool {
        if !plan.authorized(gateway).await {
            return false;
        }
        match &self.loader {
            Some(loader) => {
                loader
                    .authorize_continuation(&plan.context.principal, &plan.project, &self.id)
                    .await
            }
            None => {
                plan.registry.is_composite(&self.id)
                    && plan.platform.values().any(|id| *id == self.id)
            }
        }
    }
}

struct Pending {
    wire: String,
    id: String,
    request_id: String,
    started: Instant,
}

impl Driver {
    pub(crate) fn new(
        plan: &Plan,
        parent: ToolId,
        loader: Option<Arc<dyn crate::hook::DynamicPlatformToolLoader>>,
        admission: (&str, &str),
        gateway: &Gateway,
    ) -> (Self, Arc<dyn ChildToolHost>, CancellationToken) {
        let (work, receiver) = mpsc::channel(1);
        let view = Arc::new(RwLock::new(plan.view.clone()));
        let cancellation = gateway.lifecycle.cancellation.child_token();
        let result_limit = loader
            .as_ref()
            .map_or(stravia_worker_contract::MAX_CONTROL_FRAME_BYTES, |loader| {
                loader.result_limit()
            });
        let host: Arc<dyn ChildToolHost> = Arc::new(Host {
            view: view.clone(),
            admission: admission.0.into(),
            conversation: admission.1.into(),
            sent: Mutex::new((HashSet::new(), Budget(result_limit))),
            result_limit,
            cancellation: cancellation.clone(),
            work,
        });
        let id = stravia_runtime_contract::identifier::new_id();
        ACTIVE.lock().insert(
            id.clone(),
            (plan.context.principal.clone(), cancellation.clone()),
        );
        let lifetime = Lifetime {
            id,
            cancellation: cancellation.clone(),
        };
        (
            Self {
                lifetime,
                parent: Parent { id: parent, loader },
                view,
                receiver,
                work: None,
                pending: Vec::new(),
                deferred: Default::default(),
                deferred_bytes: 0,
                execution: None,
            },
            host,
            cancellation,
        )
    }

    pub(crate) fn attach(&mut self, execution: StartedMarkerDelivery) {
        self.execution = Some(execution);
    }

    async fn apply(&mut self, receipts: &mut Receipts) -> Result<(), PlatformToolError> {
        let work = self.work.as_mut().expect("delivered work");
        let start = work.results.len();
        for pending in self.pending.drain(..) {
            let receipt = receipts.remove(&pending.wire).expect("validated batch");
            work.push(ChildToolResult {
                id: pending.id,
                request_id: pending.request_id,
                duration_ms: pending.started.elapsed().as_millis() as i64,
                approval: None,
                is_error: receipt.is_error,
                value: child_value(receipt.value, receipt.kind),
            })?;
        }
        work.notify(start).await
    }

    pub(crate) async fn drive(
        mut self,
        gateway: &Gateway,
        run: &mut InferenceRun,
        plan: &Plan,
        observer: &RunObserver,
        delivery: &Delivery,
    ) -> Result<Vec<ToolCall>, CompositionError> {
        *self.view.write() = plan.view.clone();
        let cancellation = self.lifetime.cancellation.clone();
        let request = plan.context.cancellation.clone();
        let mut execution = self.execution.take().expect("started composition");
        let reference = execution.marker_reference().to_owned();
        let mut open = true;
        loop {
            tokio::select! { biased;
                _ = cancellation.cancelled() => return Err(CompositionError::Cancelled),
                _ = request.cancelled() => return Err(CompositionError::Cancelled),
                result = execution.result() => {
                    if cancellation.is_cancelled() || request.is_cancelled() { return Err(CompositionError::Cancelled); }
                    run.complete_marker_delivery(execution, result?).await?;
                    return Ok(Vec::new());
                }
                next = self.receiver.recv(), if open && self.work.is_none() => {
                    self.work = next;
                    open = self.work.is_some();
                }
                result = async {
                    let work = self.work.as_mut().expect("active child batch");
                    dispatch(gateway, plan, run, observer, (&self.parent, &cancellation), &reference, work).await
                }, if self.work.is_some() => {
                    let (calls, pending) = match result {
                        Ok(batch) => batch,
                        Err(error) => {
                            let work = self.work.take().expect("failed batch");
                            work.reply.send(Err(error)).map_err(|_| CompositionError::Cancelled)?;
                            continue;
                        }
                    };
                    if !calls.is_empty() {
                        self.pending = pending;
                        self.execution = Some(execution);
                        *delivery.0.lock() = Some(self);
                        return Ok(calls);
                    }
                    let work = self.work.take().expect("completed batch");
                    work.reply.send(Ok(work.results)).map_err(|_| CompositionError::Cancelled)?;
                }
            }
        }
    }
}

async fn dispatch(
    gateway: &Gateway,
    plan: &Plan,
    run: &mut InferenceRun,
    observer: &RunObserver,
    (parent, cancellation): (&Parent, &CancellationToken),
    reference: &str,
    work: &mut Work,
) -> Result<(Vec<ToolCall>, Vec<Pending>), PlatformToolError> {
    let mut calls = Vec::new();
    let mut pending = Vec::new();
    let mut bytes = 0;
    while let Some(next) = work.calls.front() {
        let platform = plan.platform.get(&next.name);
        let allowed = plan.view.tools.get(&next.name) == Some(&next.identity)
            && !platform.is_some_and(|id| plan.registry.is_composite(id));
        // 不越过异步交付点提前审批后续调用，结果因此天然保序。
        if !calls.is_empty() && (!plan.parallel || platform.is_some() || !allowed) {
            break;
        }
        let wire = if allowed && platform.is_none() {
            let wire = ToolCall::json(
                wire_id(reference),
                next.name.clone(),
                next.arguments.to_string(),
            );
            bytes += wire.arguments.len() + wire.name.len() + wire.id.len();
            if !calls.is_empty() && bytes > crate::proxy::server::PROXY_JSON_BODY_LIMIT_BYTES {
                break;
            }
            Some(wire)
        } else {
            None
        };
        let call = work.calls.pop_front().expect("front");
        if work.reply.is_closed() {
            return Err(interrupted());
        }
        if !allowed
            || bytes > crate::proxy::server::PROXY_JSON_BODY_LIMIT_BYTES
            || !parent.authorized(gateway, plan).await
        {
            if !calls.is_empty() {
                work.calls.push_front(call);
                break;
            }
            bytes = 0;
            work.push(ChildToolResult {
                id: call.id,
                request_id: plan.context.request_id.clone(),
                duration_ms: 0,
                approval: None,
                is_error: true,
                value: Value::String("Child tool unavailable or not authorized".into()),
            })?;
            work.notify(work.results.len() - 1).await?;
            continue;
        }
        if cancellation.is_cancelled() || plan.context.cancellation.is_cancelled() {
            return Err(interrupted());
        }
        if let Some(wire) = wire {
            pending.push(Pending {
                wire: wire.id.to_string(),
                id: call.id,
                request_id: plan.context.request_id.clone(),
                started: Instant::now(),
            });
            calls.push(wire);
            continue;
        }
        let id = platform.expect("authorized platform call");
        let started = Instant::now();
        let limit = plan.registry.execution_limit(id);
        let mut context = plan.context.clone();
        context.cancellation = cancellation.child_token();
        context.cancellation.cancel_with(&plan.context.cancellation);
        let isolated = context.cancellation.clone();
        let source = ExecutionSource::Child {
            run_id: context.run_id.clone(),
        };
        let key = format!("{reference}:{}", call.id);
        observer.record(RunEvent::PlatformToolStarted {
            model_turn_id: reference.into(),
            tool_id: key.clone(),
            name: call.name,
            input: None,
        });
        let execute =
            plan.registry
                .execute(gateway, id, key.clone(), call.arguments, context, source);
        let execute = crate::interaction_observation::scope::scope(Some(observer.clone()), execute);
        let result = tokio::time::timeout(
            limit,
            scope_execution(tokio::time::Instant::now(), started + limit, execute),
        )
        .await;
        let mut approval = None;
        let (is_error, value, diagnostics) = match result {
            Ok(mut delivery) => {
                let result = &mut delivery.result;
                approval = result
                    .metadata
                    .get("approval")
                    .and_then(Value::as_str)
                    .filter(|code| matches!(*code, "approved" | "denied" | "cancelled" | "expired"))
                    .map(str::to_owned);
                let allowed = !delivery.system_cancelled
                    && matches!(run.on_tool_result(result).await, Ok(HookControl::Continue));
                let value = if allowed {
                    child_value(result.content.take(), Some(result.content_kind))
                } else {
                    Value::String("Child result rejected".into())
                };
                (!allowed || result.is_error, value, delivery.diagnostics)
            }
            Err(_) => {
                isolated.cancel();
                (
                    true,
                    Value::String("Child deadline exceeded; outcome unknown".into()),
                    None,
                )
            }
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        observer.record(RunEvent::PlatformToolFinished {
            model_turn_id: reference.into(),
            tool_id: key,
            status: if is_error { "failed" } else { "completed" }.into(),
            duration_ms,
            content: None,
            diagnostics,
        });
        work.push(ChildToolResult {
            id: call.id,
            request_id: plan.context.request_id.clone(),
            duration_ms,
            approval,
            is_error,
            value,
        })?;
        work.notify(work.results.len() - 1).await?;
    }
    Ok((calls, pending))
}

/// 只有已发送且生成链提交成功，才把唯一等待者移交给下次请求。其余路径 Drop 即取消。
#[derive(Clone, Default)]
pub(crate) struct Delivery(Arc<Mutex<Option<Driver>>>);

type Key = (Principal, String);
struct Parked {
    expected: HashSet<String>,
    claim: oneshot::Sender<oneshot::Sender<Driver>>,
}
static WAITING: LazyLock<Mutex<HashMap<Key, Parked>>> = LazyLock::new(Default::default);

pub(super) fn waiting(principal: &Principal, parent: &str) -> bool {
    let waiting = WAITING.lock();
    !waiting.is_empty() && waiting.contains_key(&(principal.clone(), parent.to_owned()))
}

impl Delivery {
    /// 仅在传输已确认发送后登记匿名 ID。提交失败时没有可认领的等待者。
    pub(crate) async fn record(
        &self,
        gateway: &Gateway,
        principal: &Principal,
        generation: &mut crate::generation_chain::GenerationChainWrite,
    ) -> Result<(), crate::history_marker::HistoryMarkerError> {
        let (reference, ids) = {
            let waiting = self.0.lock();
            let Some(driver) = waiting.as_ref() else {
                return Ok(());
            };
            let reference = driver
                .execution
                .as_ref()
                .expect("parked execution")
                .marker_reference()
                .to_owned();
            let ids = driver
                .pending
                .iter()
                .map(|pending| pending.wire.clone())
                .collect::<Vec<_>>();
            (reference, ids)
        };
        super::bindings::record(gateway, principal, generation.id(), &reference, &ids).await?;
        generation.record_child_marker(reference);
        Ok(())
    }

    pub(crate) fn defer(
        &self,
        call: stravia_runtime_contract::hook::PlatformToolCall,
    ) -> Result<(), crate::history_marker::HistoryMarkerError> {
        let mut waiting = self.0.lock();
        let driver = waiting.as_mut().expect("first suspended composition");
        driver.deferred_bytes += call.call.arguments.len()
            + call.call.name.len()
            + call.call.id.len()
            + call.tool_id.as_str().len();
        if driver.deferred_bytes > crate::proxy::server::PROXY_JSON_BODY_LIMIT_BYTES {
            return Err(crate::history_marker::HistoryMarkerError::Storage(
                "Deferred calls exceed the request byte limit".into(),
            ));
        }
        driver.deferred.push_back(call);
        Ok(())
    }

    pub(crate) fn commit(&self, gateway: &Gateway, principal: &Principal, generation: &str) {
        if let Some(driver) = self.0.lock().take() {
            park(gateway, (principal.clone(), generation.to_owned()), driver);
        }
    }
}

fn park(gateway: &Gateway, key: Key, mut driver: Driver) {
    let expected = driver
        .pending
        .iter()
        .map(|pending| pending.wire.clone())
        .collect();
    let (claim, mut claimed) = oneshot::channel::<oneshot::Sender<Driver>>();
    WAITING
        .lock()
        .insert(key.clone(), Parked { expected, claim });
    gateway.lifecycle.spawn(async move {
        let execution = driver.execution.as_mut().expect("parked execution");
        let resumed = tokio::select! { biased;
            _ = driver.lifetime.cancellation.cancelled() => None,
            _ = execution.result() => None,
            claim = &mut claimed => claim.ok(),
        };
        if let Some(resumed) = resumed {
            let _ = resumed.send(driver);
        } else {
            WAITING.lock().remove(&key);
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn resume(
    gateway: &Gateway,
    run: &mut InferenceRun,
    plan: Plan,
    observer: &RunObserver,
    delivery: &Delivery,
    generation: &crate::generation_chain::GenerationChainWrite,
    (parent, mut receipts): (String, Receipts),
    admission: &crate::instance_window::InferenceAdmission,
) -> Result<(Vec<ToolCall>, Vec<String>), CompositionError> {
    let key = (plan.context.principal.clone(), parent);
    let group = {
        let mut waiting = WAITING.lock();
        let group = waiting.get(&key).ok_or(CompositionError::Invalid(
            "Invalid or expired child exchange",
        ))?;
        if group.expected.len() != receipts.len()
            || !group.expected.iter().all(|id| receipts.contains_key(id))
        {
            return Err(CompositionError::Invalid(
                "Incomplete or mismatched child tool receipts",
            ));
        }
        waiting.remove(&key).expect("claimed under lock")
    };
    let (tx, rx) = oneshot::channel();
    group
        .claim
        .send(tx)
        .map_err(|_| CompositionError::Cancelled)?;
    let mut driver = rx.await.map_err(|_| CompositionError::Cancelled)?;
    let cancellation = driver.lifetime.cancellation.clone();
    tokio::select! { biased;
        _ = cancellation.cancelled() => return Err(CompositionError::Cancelled),
        _ = plan.context.cancellation.cancelled() => return Err(CompositionError::Cancelled),
        result = async {
            if !driver.parent.authorized(gateway, &plan).await {
                return Err(CompositionError::Invalid("Composite no longer authorized"));
            }
            // 这是新的客户端请求。权限与回执已核准，交回运行中脚本前先取得本次名额。
            if let Err(error) = admission.admit().await {
                observer.mark_rejected_before_target();
                return Err(CompositionError::Admission(error));
            }
            if let Err(error) = driver.apply(&mut receipts).await {
                let work = driver.work.take().expect("failed batch");
                work.reply.send(Err(error)).map_err(|_| CompositionError::Cancelled)?;
            }
            Ok(())
        } => if let Err(error) = result {
            // 正式准入没有通过，尚未交付任何回执。继续等待同一批，不重建或重发子调用。
            if matches!(error, CompositionError::Admission(_)) {
                park(gateway, key, driver);
            }
            return Err(error);
        },
    }
    let mut completed = Vec::new();
    loop {
        let reference = driver
            .execution
            .as_ref()
            .expect("attached execution")
            .marker_reference()
            .to_owned();
        let mut deferred = std::mem::take(&mut driver.deferred);
        let calls = driver
            .drive(gateway, run, &plan, observer, delivery)
            .await?;
        if !calls.is_empty() {
            delivery
                .0
                .lock()
                .as_mut()
                .expect("suspended composition")
                .deferred = deferred;
            return Ok((calls, completed));
        }
        gateway
            .history_markers
            .publish(&plan.context.principal, std::slice::from_ref(&reference))
            .await?;
        completed.push(reference);
        let Some(call) = deferred.pop_front() else {
            return Ok((Vec::new(), completed));
        };
        if plan.context.cancellation.is_cancelled() {
            return Err(CompositionError::Cancelled);
        }
        if plan.platform.get(&call.call.name) != Some(&call.tool_id)
            || !plan.registry.is_composite(&call.tool_id)
            || !plan.authorized(gateway).await
        {
            return Err(CompositionError::Invalid(
                "Deferred composite no longer authorized",
            ));
        }
        let (mut next, host, cancellation) = Driver::new(
            &plan,
            call.tool_id.clone(),
            run.composite_loader(&call.call.name),
            generation
                .composition_admission()
                .ok_or(crate::history_marker::HistoryMarkerError::InvalidPayload)?,
            gateway,
        );
        next.deferred = deferred;
        let execution = run
            .detached_platform_execution(call, cancellation.clone())
            .with_composition(host, cancellation);
        let (_, job) = gateway
            .prepare_marker_execution(
                &plan.context.principal,
                execution,
                Some(observer.clone()),
                generation.id().to_owned(),
                None,
            )
            .await?;
        let mut started =
            gateway.start_history_marker_executions(plan.context.principal.clone(), vec![job]);
        next.attach(started.pop().expect("single deferred composition"));
        driver = next;
    }
}
