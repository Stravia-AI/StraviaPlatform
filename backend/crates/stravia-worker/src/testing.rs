//! 通过真实控制面协议驱动的内存测试节点，仅供测试依赖启用。
pub use crate::control_plane::outbound_queue_capacity;
use crate::{
    AuthenticatedWorker, ControlFrame, WorkerControlPlane, WorkerControlPlaneConfig,
    WorkerControlStream, WorkerEvent, WorkerRuntimeConnectionState, WorkerRuntimeView,
};
use futures::{
    StreamExt,
    future::{BoxFuture, abortable},
    stream::FuturesUnordered,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use stravia_worker_contract::{
    CapabilitySlot, CapacityUpdate, ExtOutcome, ExtRequest, ExtResponse, HardwareSnapshot, Hello,
    HelloAck, NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot,
    StorageSnapshot, WorkerCapability, WorkerToPlatformMessage, decode_platform_message,
    encode_worker_message,
};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

type Connection = JoinHandle<anyhow::Result<()>>;

type Handler = Arc<dyn Fn(ExtRequest) -> BoxFuture<'static, ExtOutcome> + Send + Sync>;

struct Extensions {
    handler: Mutex<Handler>,
    requests: Mutex<Vec<ExtRequest>>,
}

pub struct TestWorkerPeerBuilder {
    auth: AuthenticatedWorker,
    runtime_id: RuntimeId,
    features: Vec<String>,
    capabilities: Vec<WorkerCapability>,
    handler: Handler,
}

/// 丢弃时自动关闭对端；需要等待控制面完成断连时显式调用 `disconnect`。
pub struct TestWorkerPeer {
    extensions: Arc<Extensions>,
    updates: Option<mpsc::Sender<Vec<CapabilitySlot>>>,
    connection: Option<Connection>,
}

impl TestWorkerPeer {
    pub fn builder(auth: AuthenticatedWorker) -> TestWorkerPeerBuilder {
        TestWorkerPeerBuilder {
            auth,
            runtime_id: RuntimeId::new(crate::crypto::new_uuid_v7()),
            features: WorkerControlPlaneConfig::default().supported_features,
            capabilities: vec![],
            handler: Arc::new(|req| {
                Box::pin(async move {
                    ExtOutcome::Ok {
                        payload: req.payload,
                        encoding: None,
                        compressed_bytes: None,
                        decompressed_bytes: None,
                    }
                })
            }),
        }
    }

    /// 仅影响后续请求。已经开始的 handler 可以异步等待屏障，不阻塞其他请求和心跳。
    pub fn set_ext_handler<F, Fut>(&self, handler: F)
    where
        F: Fn(ExtRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ExtOutcome> + Send + 'static,
    {
        *self.extensions.handler.lock() = Arc::new(move |req| Box::pin(handler(req)));
    }

    pub fn recorded_ext_requests(&self) -> Vec<ExtRequest> {
        self.extensions.requests.lock().clone()
    }

    /// 将更新排入发送队列。需要观察处理结果时，请先订阅控制面的容量通知。
    pub async fn push_capacity_update(&self, slots: Vec<CapabilitySlot>) -> anyhow::Result<()> {
        self.updates
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("peer disconnected"))?
            .send(slots)
            .await?;
        Ok(())
    }

    pub async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.updates.take();
        if let Some(connection) = self.connection.as_mut() {
            let result = connection.await;
            self.connection.take();
            result??;
        }
        Ok(())
    }
}

impl TestWorkerPeerBuilder {
    pub fn runtime_id(mut self, id: &str) -> Self {
        self.runtime_id = RuntimeId::new(id);
        self
    }
    pub fn capabilities(mut self, capabilities: Vec<WorkerCapability>) -> Self {
        self.capabilities = capabilities;
        self
    }
    pub fn features(mut self, features: Vec<impl Into<String>>) -> Self {
        self.features = features.into_iter().map(Into::into).collect();
        self
    }
    pub fn ext_handler<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(ExtRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ExtOutcome> + Send + 'static,
    {
        self.handler = Arc::new(move |req| Box::pin(handler(req)));
        self
    }

    pub async fn connect(self, plane: &Arc<WorkerControlPlane>) -> anyhow::Result<TestWorkerPeer> {
        let (server, mut peer) = WorkerControlStream::duplex(32);
        let worker_id = self.auth.worker.id.clone();
        let hello = hello(self.runtime_id.clone(), self.features, self.capabilities);
        peer.sink
            .send(ControlFrame::Text(encode_worker_message(&hello)?))
            .await?;
        let events = plane.subscribe_events();
        let control = plane.clone();
        let server = tokio::spawn(async move { control.serve_connection(self.auth, server).await });
        let extensions = Arc::new(Extensions {
            handler: Mutex::new(self.handler),
            requests: Mutex::new(Vec::new()),
        });
        let (updates, rx) = mpsc::channel(16);
        let ready = async {
            wait_for_publication(events, &worker_id, &self.runtime_id).await?;
            anyhow::ensure!(
                plane
                    .worker_runtime_state(&worker_id)
                    .is_some_and(|s| s.connection_state.is_online()
                        && s.runtime_id.as_ref() == Some(&self.runtime_id)),
                "worker no longer online"
            );
            Ok(())
        };
        let connection = start_peer(peer, server, rx, extensions.clone(), ready).await?;
        Ok(TestWorkerPeer {
            extensions,
            updates: Some(updates),
            connection: Some(connection),
        })
    }
}

async fn wait_for_publication(
    mut events: broadcast::Receiver<WorkerEvent>,
    id: &str,
    runtime: &RuntimeId,
) -> anyhow::Result<()> {
    // 同一批初始事件中，任务通知排在容量通知之后，且二者都晚于租约确认。
    let mut online_at = None;
    loop {
        match events.recv().await? {
            WorkerEvent::WorkerState {
                worker_id,
                runtime_id: Some(runtime_id),
                connection_state: WorkerRuntimeConnectionState::Online,
                timestamp_ms,
                ..
            } if worker_id == id && &runtime_id == runtime => online_at = Some(timestamp_ms),
            WorkerEvent::WorkerTasksChanged {
                worker_id,
                timestamp_ms,
                ..
            } if worker_id == id && Some(timestamp_ms) == online_at => return Ok(()),
            _ => {}
        }
    }
}

async fn receive_ack(peer: &mut WorkerControlStream) -> anyhow::Result<()> {
    let Some(ControlFrame::Text(text)) = peer.source.recv().await? else {
        anyhow::bail!("missing HelloAck")
    };
    let PlatformToWorkerMessage::HelloAck(ack) = decode_platform_message(&text)? else {
        anyhow::bail!("expected HelloAck")
    };
    if let HelloAck::Rejected { code, .. } = *ack {
        anyhow::bail!("worker admission rejected: {code:?}")
    }
    Ok(())
}

async fn start_peer(
    mut peer: WorkerControlStream,
    mut server: Connection,
    updates: mpsc::Receiver<Vec<CapabilitySlot>>,
    extensions: Arc<Extensions>,
    ready: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<Connection> {
    let timeout = WorkerControlPlaneConfig::default().hello_timeout;
    let ack = tokio::time::timeout(timeout, receive_ack(&mut peer)).await;
    if let Err(error) = ack {
        drop(peer);
        server.abort();
        match server.await {
            Err(join) if join.is_cancelled() => {}
            result => result??,
        }
        return Err(error.into());
    }
    if let Err(error) = ack? {
        drop(peer);
        server.await??;
        return Err(error);
    }
    // 等待发布期间也要消费握手后的补发帧，避免双工队列填满后双方互等。
    let mut client = Box::pin(serve(peer, updates, extensions));
    let admission = tokio::select! {
        result = &mut server => {
            result??;
            anyhow::bail!("control connection closed during admission");
        }
        result = &mut client => result.and(Err(anyhow::anyhow!("peer closed during admission"))),
        result = async { tokio::time::timeout(timeout, ready).await? } => result,
    };
    if let Err(error) = admission {
        drop(client);
        server.await??;
        return Err(error);
    }
    Ok(tokio::spawn(async move {
        let result = client.await;
        server.await??;
        result
    }))
}

fn hello(
    runtime_id: RuntimeId,
    features: Vec<String>,
    capabilities: Vec<WorkerCapability>,
) -> WorkerToPlatformMessage {
    let runtime = RuntimeSnapshot {
        worker_software_version: "1.0.0".into(),
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: features,
        installed_components: vec![],
        installed_engines: vec![],
    };
    WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: runtime.protocol_version,
        supported_features: runtime.supported_features.clone(),
        worker_software_version: runtime.worker_software_version.clone(),
        runtime_id,
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".into(),
                arch: "x86_64".into(),
                hostname: None,
                cpu_model: "test".into(),
                cpu_cores: 1,
                total_memory_bytes: 1 << 30,
                available_memory_bytes: 1 << 30,
                gpu_devices: vec![],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 1 << 30,
                    runtime_root_available_bytes: 1 << 30,
                    state_dir_available_bytes: None,
                },
            },
            runtime,
            models: vec![],
            capability_slots: vec![],
            available_capabilities: capabilities,
        },
        active_task_ids: vec![],
        completed_unacked_task_ids: vec![],
        active_ext_sessions: vec![],
        active_download_jobs: vec![],
    }))
}

async fn serve(
    mut peer: WorkerControlStream,
    mut updates: mpsc::Receiver<Vec<CapabilitySlot>>,
    extensions: Arc<Extensions>,
) -> anyhow::Result<()> {
    let mut pending = FuturesUnordered::new();
    let mut cancellations = HashMap::new();
    let mut seq = 0;
    loop {
        let msg = tokio::select! {
            slots = updates.recv() => {
                let Some(capability_slots) = slots else {return Ok(())};
                seq += 1;
                WorkerToPlatformMessage::CapacityUpdate(CapacityUpdate {seq, capability_slots})
            }
            Some(response) = pending.next(), if !pending.is_empty() => {
                let Ok(response): Result<ExtResponse, _> = response else { continue };
                cancellations.remove(&(response.request_id.clone(), response.namespace.clone()));
                WorkerToPlatformMessage::ExtResponse(Box::new(response))
            }
            frame = peer.source.recv() => match frame? {
                None | Some(ControlFrame::Close(_)) => return Ok(()),
                Some(ControlFrame::Ping(bytes)) => {
                    if peer.sink.send(ControlFrame::Pong(bytes)).await.is_err() {
                        return Ok(());
                    }
                    continue;
                }
                Some(ControlFrame::Pong(_)) => continue,
                Some(ControlFrame::Binary(_)) => anyhow::bail!("unexpected binary control frame"),
                Some(ControlFrame::Text(text)) => match decode_platform_message(&text)? {
                    PlatformToWorkerMessage::Heartbeat(hb) => WorkerToPlatformMessage::Heartbeat(hb),
                    PlatformToWorkerMessage::ExtRequest(req) => {
                        extensions.requests.lock().push((*req).clone());
                        let handler = extensions.handler.lock().clone();
                        let key = (req.request_id.clone(), req.namespace.clone());
                        let (response, abort) = abortable(async move {
                            ExtResponse { request_id: req.request_id.clone(), namespace: req.namespace.clone(), outcome: handler(*req).await }
                        });
                        cancellations.insert(key, abort);
                        pending.push(response);
                        continue;
                    }
                    PlatformToWorkerMessage::ExtCancel(cancel) => {
                        if let Some(abort) = cancellations.remove(&(cancel.request_id, cancel.namespace)) {
                            abort.abort();
                        }
                        continue;
                    }
                    _ => continue,
                }
            }
        };
        let text = encode_worker_message(&msg)?;
        if peer.sink.send(ControlFrame::Text(text)).await.is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_worker_contract::{
        RequestId, TaskError, TaskErrorCode, decode_worker_message, encode_platform_message,
    };

    fn state() -> Arc<Extensions> {
        Arc::new(Extensions {
            handler: Mutex::new(Arc::new(|_| Box::pin(std::future::pending()))),
            requests: Mutex::new(vec![]),
        })
    }

    #[tokio::test]
    async fn rejected_or_malformed_ack_joins_the_server_before_returning() -> anyhow::Result<()> {
        use stravia_worker_contract::HelloRejectCode;
        let rejected = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Rejected {
            code: HelloRejectCode::WorkerDisabled,
            message: "disabled".into(),
            platform_protocol_version: ProtocolVersion::CURRENT,
            retryable: false,
        }));
        for text in [encode_platform_message(&rejected)?, "not json".into()] {
            let (mut server, peer) = WorkerControlStream::duplex(1);
            let (done, mut closed) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                server.sink.send(ControlFrame::Text(text)).await?;
                assert!(server.source.recv().await?.is_none());
                done.send(()).unwrap();
                Ok(())
            });
            let (_updates, rx) = mpsc::channel(1);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                start_peer(peer, task, rx, state(), std::future::pending()),
            )
            .await?;
            assert!(result.is_err());
            closed.try_recv()?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn publication_waits_for_matching_runtime_and_final_task_event() -> anyhow::Result<()> {
        let (tx, events) = broadcast::channel(8);
        let runtime = RuntimeId::new("current");
        let published = wait_for_publication(events, "node", &runtime);
        tokio::pin!(published);
        let tasks = WorkerEvent::WorkerTasksChanged {
            worker_id: "node".into(),
            timestamp_ms: 1,
            active_task_ids: vec![],
        };
        for id in ["previous", "current"] {
            tx.send(WorkerEvent::WorkerState {
                worker_id: "node".into(),
                runtime_id: Some(RuntimeId::new(id)),
                connection_state: WorkerRuntimeConnectionState::Online,
                admin_state: None,
                timestamp_ms: 1,
            })?;
            assert!(futures::poll!(&mut published).is_pending());
            tx.send(tasks.clone())?;
        }
        assert!(futures::poll!(&mut published).is_ready());
        Ok(())
    }

    #[tokio::test]
    async fn replies_to_a_closed_server_are_normal_disconnects() -> anyhow::Result<()> {
        let (mut server, peer) = WorkerControlStream::duplex(1);
        let (_updates, rx) = mpsc::channel(1);
        server
            .sink
            .send(ControlFrame::Ping(Default::default()))
            .await?;
        drop(server);
        serve(peer, rx, state()).await
    }

    #[tokio::test]
    async fn stalled_handler_does_not_block_another_request_or_disconnect() -> anyhow::Result<()> {
        let (mut server, peer) = WorkerControlStream::duplex(4);
        let state = Arc::new(Extensions {
            handler: Mutex::new(Arc::new(|req| {
                Box::pin(async move {
                    if req.op == "stall" {
                        std::future::pending::<()>().await;
                    }
                    ExtOutcome::Err {
                        error: TaskError::new(TaskErrorCode::SlotBusy, "busy"),
                    }
                })
            })),
            requests: Mutex::new(vec![]),
        });
        let (updates, rx) = mpsc::channel(1);
        let task = tokio::spawn(serve(peer, rx, state.clone()));
        for op in ["stall", "fail"] {
            let msg = PlatformToWorkerMessage::ExtRequest(Box::new(ExtRequest {
                request_id: RequestId::new(op),
                namespace: "ext.test".into(),
                op: op.into(),
                timeout_ms: 2000,
                payload: serde_json::Value::Null,
                transfer_grants: Default::default(),
            }));
            server
                .sink
                .send(ControlFrame::Text(encode_platform_message(&msg)?))
                .await?;
        }
        let Some(ControlFrame::Text(text)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), server.source.recv()).await??
        else {
            anyhow::bail!("missing response")
        };
        let WorkerToPlatformMessage::ExtResponse(response) = decode_worker_message(&text)? else {
            anyhow::bail!("expected response")
        };
        assert_eq!(response.request_id.as_str(), "fail");
        assert!(
            matches!(response.outcome, ExtOutcome::Err {error} if error.code == TaskErrorCode::SlotBusy)
        );
        assert_eq!(state.requests.lock().len(), 2);
        drop(updates);
        task.await??;
        Ok(())
    }
}
