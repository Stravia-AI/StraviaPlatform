use super::*;

// 与数据库写入分离，但同一 Trace 的 Flush、Finish 和 Pin 必须按提交顺序执行。
// 单消费者也避免并发堆积 CAS 回填正文；队列只保留句柄和晋升元数据。
pub(super) struct TraceQueue(mpsc::Sender<DeferredTraceAction>);

impl TraceQueue {
    pub(super) fn spawn(
        store: ObservationStore,
        recorder: crate::flight_recorder::FlightRecorderEngine,
        active: Arc<Mutex<HashMap<String, crate::flight_recorder::FlightTraceHandle>>>,
        days: crate::interaction_observation::partition::DayHints,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel(QUEUE_CAPACITY);
        let worker = async move {
            while let Some(action) = rx.recv().await {
                match action {
                    DeferredTraceAction::FlushTrace { trace } => flush(trace).await,
                    DeferredTraceAction::FlushActive(runs) => {
                        for id in runs {
                            // 先前的 Finalize 可能已完成并移除了句柄。
                            let trace = active.lock().get(&id).cloned();
                            if let Some(trace) = trace {
                                flush(trace).await;
                            }
                        }
                    }
                    DeferredTraceAction::FinalizeTrace {
                        run_id,
                        interaction_id,
                        trace,
                        promotion,
                    } => {
                        finalize_and_maybe_pin(
                            &store,
                            &recorder,
                            &active,
                            run_id,
                            interaction_id,
                            trace,
                            promotion.map(|p| *p),
                        )
                        .await;
                    }
                    DeferredTraceAction::Drain(done) => {
                        let _ = done.send(());
                    }
                }
            }
        };
        (
            Self(tx),
            tokio::spawn(crate::interaction_observation::partition::HINTS.scope(days, worker)),
        )
    }

    pub(super) async fn submit(&self, action: DeferredTraceAction) {
        if self.0.capacity() == 0 {
            tracing::warn!(
                capacity = QUEUE_CAPACITY,
                "trace queue full; applying backpressure"
            );
        }
        self.0
            .send(action)
            .await
            .expect("trace worker stopped before writer");
    }

    pub(super) async fn after_commit(&self, in_batch: bool, action: DeferredTraceAction) {
        if in_batch {
            BATCH_POST_COMMIT.with(|cell| cell.borrow_mut().actions.push(action));
        } else {
            self.submit(action).await;
        }
    }

    pub(super) async fn drain(&self) {
        let (done, rx) = oneshot::channel();
        self.submit(DeferredTraceAction::Drain(done)).await;
        rx.await.expect("trace worker stopped during drain");
    }
}

async fn flush(trace: crate::flight_recorder::FlightTraceHandle) {
    if let Err(error) = trace.flush().await {
        trace.mark_observation_gap();
        tracing::warn!(trace_id = trace.trace_id(), %error, "run trace flush failed");
    }
}
