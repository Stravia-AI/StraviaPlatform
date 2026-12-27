use super::*;
use crate::seams::{
    WorkerExtensionContext, WorkerExtensionHandler, WorkerExtensionStreamInfo, WorkerStream,
};
use stravia_worker_contract::{ExtEvent, decode_platform_message};

fn notice(rx: &mut mpsc::Receiver<OutboundCommand>) -> bool {
    let OutboundCommand::Frame(text) = rx.try_recv().unwrap() else {
        panic!("expected frame")
    };
    let PlatformToWorkerMessage::DrainNotice(notice) = decode_platform_message(&text).unwrap()
    else {
        panic!("expected drain notice")
    };
    notice.draining
}

#[tokio::test]
async fn runtime_drain_is_independent_of_admin_refresh_and_fences_dispatch() {
    let (plane, mut rx) = online();
    let mut events = plane.event_tx.subscribe();
    let drain = |value| {
        plane
            .set_runtime_drain("worker", None, value, None)
            .unwrap()
    };
    let job = || ComponentUninstall {
        job_id: JobId::new("job"),
        component_id: ComponentId::new("engine"),
        drain_mode: Default::default(),
    };
    assert!(
        plane
            .set_runtime_drain("worker", Some(2), true, None)
            .is_err()
    );
    assert!(!plane.is_runtime_draining("worker"));
    drain(true);
    drain(true);
    assert!(notice(&mut rx));
    assert!(events.try_recv().is_err());
    let mut record = worker_record();
    plane.notify_worker_state_updated(&record);
    assert!(matches!(
        events.try_recv().unwrap(),
        WorkerEvent::WorkerState {
            admin_state: Some(WorkerAdminState::Active),
            ..
        }
    ));
    let task = TaskSubmit {
        task_id: TaskId::new("task"),
        engine_id: WorkerEngineId::new("engine"),
        model_id: stravia_worker_contract::WorkerModelId::new("model"),
        timeout_ms: 1000,
        transfer_grants: Default::default(),
        stream_id: None,
        payload: TaskPayload::Custom {
            operation: "test".into(),
            params: Default::default(),
        },
    };
    assert!(matches!(
        plane.submit_task("worker", task).await,
        Err(WorkerDispatchError::WorkerDraining { .. })
    ));
    assert!(matches!(
        plane.component_uninstall("worker", job()).await,
        Err(WorkerDispatchError::WorkerDraining { .. })
    ));
    drain(false);
    assert!(!notice(&mut rx));
    assert!(
        !plane
            .disconnect_if_drained("worker", None, None)
            .await
            .unwrap()
    );
    let _handle = plane.component_uninstall("worker", job()).await.unwrap();
    rx.try_recv().unwrap();
    drain(true);
    assert!(notice(&mut rx));
    assert!(
        !plane
            .disconnect_if_drained("worker", None, None)
            .await
            .unwrap()
    );
    record.admin_state = WorkerAdminState::Draining;
    plane.notify_worker_state_updated(&record);
    drain(false);
    assert!(rx.try_recv().is_err());
    assert!(plane.state.read().workers["worker"].is_draining());
}

struct Extension(anyhow::Result<bool>);

#[async_trait::async_trait]
impl WorkerExtensionHandler for Extension {
    fn namespace(&self) -> &str {
        "test"
    }

    async fn worker_busy(&self, ctx: &WorkerExtensionContext) -> anyhow::Result<bool> {
        assert_eq!(ctx.worker_id, "worker");
        assert_eq!(ctx.runtime_id.as_str(), "rt");
        tokio::task::yield_now().await;
        self.0.as_ref().copied().map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn handle_event(&self, _: &WorkerExtensionContext, _: ExtEvent) -> anyhow::Result<()> {
        unreachable!()
    }
    async fn handle_stream(
        &self,
        _: WorkerExtensionStreamInfo,
        _: WorkerStream,
    ) -> anyhow::Result<()> {
        unreachable!()
    }
}

#[tokio::test]
async fn retirement_rechecks_drain_after_async_extension_query() {
    let (plane, _rx) = online();
    let install = |result| {
        *plane.seams.extension_registry.write() =
            WorkerExtensionRegistry::new(vec![Arc::new(Extension(result))]).unwrap();
    };
    let retire = || plane.disconnect_if_drained("worker", None, None);
    plane.set_runtime_drain("worker", None, true, None).unwrap();
    install(Ok(true));
    assert!(!retire().await.unwrap());
    install(Err(anyhow::anyhow!("busy query failed")));
    assert!(retire().await.is_err());
    install(Ok(false));
    let begin_check = || {
        let mut check = Box::pin(retire());
        assert!(
            check
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        check
    };
    let check = begin_check();
    install(Ok(true));
    assert!(!check.await.unwrap());
    install(Ok(false));
    let check = begin_check();
    plane
        .set_runtime_drain("worker", None, false, None)
        .unwrap();
    plane.set_runtime_drain("worker", None, true, None).unwrap();
    assert!(!check.await.unwrap());
    assert!(retire().await.unwrap());
    assert!(!plane.is_runtime_draining("worker"));
}

#[tokio::test]
async fn no_extensions_retire_idle_worker_and_failed_resume_keeps_fence() {
    let (plane, rx) = online();
    plane.set_runtime_drain("worker", None, true, None).unwrap();
    drop(rx);
    assert!(
        plane
            .set_runtime_drain("worker", None, false, None)
            .is_err()
    );
    assert!(plane.is_runtime_draining("worker"));
    assert!(
        plane
            .disconnect_if_drained("worker", None, None)
            .await
            .unwrap()
    );
}
