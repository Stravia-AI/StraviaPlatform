use super::*;
use crate::seams::{
    CeSingleWorkerAdmissionPolicy, CeWorkerEntitlementProvider, WorkerExtensionRegistry,
};
use crate::store::{WorkerStorage, WorkerStore};
use stravia_runtime_contract::SettingsStore;

struct NoStorage;
impl WorkerStorage for NoStorage {
    fn settings(&self) -> &dyn SettingsStore {
        unreachable!()
    }
    fn workers(&self) -> &dyn WorkerStore {
        unreachable!()
    }
}

fn online() -> (WorkerControlPlane, mpsc::Receiver<OutboundCommand>) {
    let plane = WorkerControlPlane::new(
        Arc::new(NoStorage),
        "test".into(),
        WorkerControlSeams {
            admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
                CeSingleWorkerAdmissionPolicy,
            ))),
            entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
                CeWorkerEntitlementProvider,
            ))),
            extension_registry: Arc::new(parking_lot::RwLock::new(
                WorkerExtensionRegistry::new(vec![]).unwrap(),
            )),
        },
        Default::default(),
    );
    let mut slot = WorkerSlotState::new(&worker_record());
    slot.last_runtime_id = Some(RuntimeId::new("rt"));
    let (outbound_tx, rx) = mpsc::channel(16);
    slot.connection_state = WorkerRuntimeConnectionState::Online;
    slot.active_conn = Some(ActiveConnectionHandle {
        conn_id: 1,
        paused: false,
        runtime_id: RuntimeId::new("rt"),
        outbound_tx,
        close_signal_tx: watch::channel(None).0,
    });
    plane.state.write().workers.insert("worker".into(), slot);
    (plane, rx)
}

#[path = "drain_tests.rs"]
mod drain;

fn worker_record() -> WorkerRecord {
    WorkerRecord {
        id: "worker".into(),
        deployment_mode: DeploymentMode::Remote,
        name: String::new(),
        notes: String::new(),
        tags: vec![],
        admin_state: WorkerAdminState::Active,
        node_policy: Default::default(),
        cost_config_json: None,
        hardware_snapshot: None,
        runtime_snapshot: None,
        last_seen_at: None,
        created_at: 0,
        updated_at: 0,
    }
}

fn gc() -> StorageGcRequest {
    StorageGcRequest {
        request_id: RequestId::new("gc"),
        dry_run: true,
        prune_stale_staging: false,
    }
}

async fn check_cleanup<T, F: Future<Output = Result<T, WorkerDispatchError>>>(
    plane: &WorkerControlPlane,
    call: impl Fn() -> F,
    table: Table<T, RequestId>,
) {
    let count = || {
        table(
            &mut plane
                .state
                .write()
                .workers
                .get_mut("worker")
                .unwrap()
                .pending,
        )
        .len()
    };
    let mut pending = Box::pin(call());
    assert!(
        pending
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    assert_eq!(count(), 1);
    drop(pending);
    assert_eq!(count(), 0);
    assert!(matches!(
        call().await,
        Err(WorkerDispatchError::Timeout { .. })
    ));
    assert_eq!(count(), 0);
}

#[tokio::test(start_paused = true)]
async fn drop_and_timeout_clear_pending_rpc() {
    use stravia_worker_contract::{HubKind, HubResolveQuery, WorkerModelId};
    let (plane, frames) = online();
    let timeout = Duration::from_secs(1);
    let request_id = RequestId::new("request");
    let preflight = ComponentPreflight {
        request_id: request_id.clone(),
        component_id: ComponentId::new("engine"),
        variant: None,
        version: None,
        required_disk_bytes: None,
    };
    let resolve = HubResolveRequest {
        request_id: request_id.clone(),
        hub: HubKind::HuggingFace,
        endpoint_base_url: None,
        query: HubResolveQuery::Search {
            query: "model".into(),
            tags: vec![],
            limit: None,
        },
        gated_credential: None,
        timeout_ms: 1000,
    };
    let delete = ModelDeleteRequest {
        request_id: request_id.clone(),
        engine_id: WorkerEngineId::new("engine"),
        worker_model_id: WorkerModelId::new("model"),
        run_gc: false,
    };
    let probe = ModelProbeLocalRequest {
        request_id: request_id.clone(),
        path: "model".into(),
        engine_id: None,
    };
    let import = ModelImportLocalRequest {
        request_id,
        engine_id: delete.engine_id.clone(),
        worker_model_id: delete.worker_model_id.clone(),
        source_paths: vec![],
        copy_into_pool: false,
    };
    check_cleanup(
        &plane,
        || plane.component_preflight("worker", preflight.clone(), timeout),
        |p| &mut p.component_preflights,
    )
    .await;
    check_cleanup(
        &plane,
        || plane.hub_resolve("worker", resolve.clone()),
        |p| &mut p.hub_resolves,
    )
    .await;
    check_cleanup(
        &plane,
        || plane.delete_model("worker", delete.clone(), timeout),
        |p| &mut p.model_deletes,
    )
    .await;
    check_cleanup(
        &plane,
        || plane.probe_local_models("worker", probe.clone(), timeout),
        |p| &mut p.model_probes,
    )
    .await;
    check_cleanup(
        &plane,
        || plane.import_local_models("worker", import.clone(), timeout),
        |p| &mut p.model_imports,
    )
    .await;
    check_cleanup(
        &plane,
        || plane.storage_gc("worker", gc(), timeout),
        |p| &mut p.storage_gcs,
    )
    .await;
    assert_eq!(frames.len(), 12);
}

#[tokio::test(start_paused = true)]
async fn stale_drop_does_not_cancel_replacement() {
    let (plane, mut frames) = online();
    let timeout = Duration::from_secs(1);
    let start = || {
        let mut call = Box::pin(plane.storage_gc("worker", gc(), timeout));
        assert!(
            call.as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        call
    };
    let old = start();
    assert!(matches!(
        plane.storage_gc("worker", gc(), timeout).await,
        Err(WorkerDispatchError::InvalidInput(_))
    ));
    plane
        .state
        .write()
        .workers
        .get_mut("worker")
        .unwrap()
        .abort_short_lived_rpcs();
    let replacement = start();
    drop(old);
    let response = StorageGcResponse {
        request_id: gc().request_id,
        reclaimed_bytes: 42,
        removed_blob_count: 1,
        removed_staging_dirs: 0,
        error: None,
    };
    assert!(
        plane
            .handle_inbound_message(
                "worker",
                &RuntimeId::new("rt"),
                WorkerToPlatformMessage::StorageGcResponse(response.clone())
            )
            .await
            .is_ok()
    );
    assert_eq!(replacement.await.unwrap(), response);
    assert_eq!(frames.len(), 2);
    frames.close();
    assert!(matches!(
        plane.storage_gc("worker", gc(), timeout).await,
        Err(WorkerDispatchError::Disconnected { .. })
    ));
    assert!(
        plane.state.read().workers["worker"]
            .pending
            .storage_gcs
            .is_empty()
    );
}
