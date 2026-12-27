use super::*;

type Waiters<T, K = RequestId> = HashMap<K, (u64, oneshot::Sender<T>)>;
type Table<T, K> = fn(&mut PendingRpcs) -> &mut Waiters<T, K>;

// 短 RPC 随连接断开而结束；扩展请求可跨重连宽限期，单独保留。
#[derive(Default)]
pub(super) struct PendingRpcs {
    pub(super) stream_opens: Waiters<Result<(), TaskError>, StreamId>,
    pub(super) component_preflights: Waiters<ComponentPreflightResult>,
    pub(super) hub_resolves: Waiters<HubResolveResponse>,
    pub(super) model_deletes: Waiters<ModelDeleteResponse>,
    pub(super) model_probes: Waiters<ModelProbeLocalResponse>,
    pub(super) model_imports: Waiters<ModelImportLocalResponse>,
    pub(super) storage_gcs: Waiters<StorageGcResponse>,
}

// 外层 select! 可直接丢弃 Future。只关闭本次登记的通道，避免旧 Future
// 在回包或重连后误删复用同一标识的新等待者。短 RPC 没有线上的 Cancel 帧。
struct Pending<'a, T, K: Eq + std::hash::Hash> {
    plane: &'a WorkerControlPlane,
    worker_id: &'a str,
    table: Table<T, K>,
    key: Option<K>,
    generation: u64,
}

impl<T, K: Eq + std::hash::Hash> Drop for Pending<'_, T, K> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let mut state = self.plane.state.write();
        if let Some(slot) = state.workers.get_mut(self.worker_id) {
            let table = (self.table)(&mut slot.pending);
            if table
                .get(&key)
                .is_some_and(|(id, _)| *id == self.generation)
            {
                table.remove(&key);
            }
        }
    }
}

impl WorkerControlPlane {
    async fn call_rpc<T, K: Eq + std::hash::Hash + Clone + std::fmt::Display>(
        &self,
        worker_id: &str,
        key: K,
        message: PlatformToWorkerMessage,
        timeout: Duration,
        table: Table<T, K>,
    ) -> Result<T, WorkerDispatchError> {
        let encoded = encode_dispatch(&message)?;
        let text = Self::requires_text(&message);
        drop(message);
        let (tx, rx) = oneshot::channel();
        let generation = self.alloc_id();
        {
            let mut state = self.state.write();
            let slot = state.workers.get_mut(worker_id).ok_or_else(|| {
                WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                }
            })?;
            if table(&mut slot.pending).contains_key(&key) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate RPC id {key}"
                )));
            }
            // 入队与登记共用一次写锁；入队失败不留下等待者，回包也不会抢先取走它。
            slot.enqueue(encoded, text)?;
            table(&mut slot.pending).insert(key.clone(), (generation, tx));
        }
        let mut pending = Pending {
            plane: self,
            worker_id,
            table,
            key: Some(key),
            generation,
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(result) => {
                // 回包或断连已移除等待者。
                pending.key = None;
                result.map_err(|_| WorkerDispatchError::Disconnected {
                    worker_id: worker_id.to_owned(),
                })
            }
            Err(_) => Err(WorkerDispatchError::Timeout {
                worker_id: worker_id.to_owned(),
            }),
        }
    }

    pub(super) fn complete_rpc<T, K: Eq + std::hash::Hash>(
        &self,
        worker_id: &str,
        key: K,
        result: T,
        table: Table<T, K>,
    ) {
        let waiter = self
            .state
            .write()
            .workers
            .get_mut(worker_id)
            .and_then(|slot| table(&mut slot.pending).remove(&key));
        if let Some((_, tx)) = waiter {
            let _ = tx.send(result);
        }
    }

    pub async fn open_stream(
        &self,
        worker_id: &str,
        open: OpenStream,
        timeout: Duration,
    ) -> Result<(), WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            open.stream_id.clone(),
            PlatformToWorkerMessage::OpenStream(open),
            timeout,
            |p| &mut p.stream_opens,
        )
        .await?
        .map_err(WorkerDispatchError::Rejected)
    }

    pub async fn component_preflight(
        &self,
        worker_id: &str,
        req: ComponentPreflight,
        timeout: Duration,
    ) -> Result<ComponentPreflightResult, WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::ComponentPreflight(req),
            timeout,
            |p| &mut p.component_preflights,
        )
        .await
    }

    pub async fn hub_resolve(
        &self,
        worker_id: &str,
        req: HubResolveRequest,
    ) -> Result<HubResolveResponse, WorkerDispatchError> {
        let timeout = Duration::from_millis(req.timeout_ms.max(1));
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::HubResolveRequest(Box::new(req)),
            timeout,
            |p| &mut p.hub_resolves,
        )
        .await
    }

    pub async fn delete_model(
        &self,
        worker_id: &str,
        req: ModelDeleteRequest,
        timeout: Duration,
    ) -> Result<ModelDeleteResponse, WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::ModelDeleteRequest(req),
            timeout,
            |p| &mut p.model_deletes,
        )
        .await
    }

    pub async fn probe_local_models(
        &self,
        worker_id: &str,
        req: ModelProbeLocalRequest,
        timeout: Duration,
    ) -> Result<ModelProbeLocalResponse, WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::ModelProbeLocalRequest(req),
            timeout,
            |p| &mut p.model_probes,
        )
        .await
    }

    pub async fn import_local_models(
        &self,
        worker_id: &str,
        req: ModelImportLocalRequest,
        timeout: Duration,
    ) -> Result<ModelImportLocalResponse, WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::ModelImportLocalRequest(req),
            timeout,
            |p| &mut p.model_imports,
        )
        .await
    }

    pub async fn storage_gc(
        &self,
        worker_id: &str,
        req: StorageGcRequest,
        timeout: Duration,
    ) -> Result<StorageGcResponse, WorkerDispatchError> {
        self.call_rpc(
            worker_id,
            req.request_id.clone(),
            PlatformToWorkerMessage::StorageGcRequest(req),
            timeout,
            |p| &mut p.storage_gcs,
        )
        .await
    }

    pub async fn ext_request(
        &self,
        worker_id: &str,
        req: ExtRequest,
    ) -> Result<ExtResponse, WorkerDispatchError> {
        let key = (req.request_id.clone(), req.namespace.clone());
        let timeout = Duration::from_millis(req.timeout_ms.max(1));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if matches!(
                slot.admin_state,
                WorkerAdminState::Disabled | WorkerAdminState::Revoked
            ) {
                return Err(WorkerDispatchError::WorkerNotActive {
                    worker_id: worker_id.to_owned(),
                    admin_state: slot.admin_state,
                });
            }
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if slot.pending_ext_requests.contains_key(&key) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate ext request_id {} for namespace {}",
                    key.0, key.1
                )));
            }
            slot.pending_ext_requests.insert(key.clone(), tx);
        }
        if let Err(err) = self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ExtRequest(Box::new(req)),
        ) {
            self.state
                .write()
                .workers
                .get_mut(worker_id)
                .and_then(|s| s.pending_ext_requests.remove(&key));
            return Err(err);
        }
        // 外层 select!/超时会直接丢弃 Future，不能只在内部计时器触发时清理等待者。
        struct PendingExt<'a> {
            registry: &'a WorkerControlPlane,
            worker_id: &'a str,
            key: (RequestId, String),
            reason: Option<TaskCancelReason>,
        }
        impl Drop for PendingExt<'_> {
            fn drop(&mut self) {
                let Some(reason) = self.reason.take() else {
                    return;
                };
                let removed = self
                    .registry
                    .state
                    .write()
                    .workers
                    .get_mut(self.worker_id)
                    .and_then(|slot| slot.pending_ext_requests.remove(&self.key));
                if removed.is_some() {
                    let _ = self.registry.send_to_online_worker(
                        self.worker_id,
                        &PlatformToWorkerMessage::ExtCancel(ExtCancel {
                            request_id: self.key.0.clone(),
                            namespace: self.key.1.clone(),
                            reason,
                        }),
                    );
                }
            }
        }
        let mut pending = PendingExt {
            registry: self,
            worker_id,
            key,
            reason: Some(TaskCancelReason::CallerDisconnected),
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(result) => {
                pending.reason = None;
                result.map_err(|_| WorkerDispatchError::Disconnected {
                    worker_id: worker_id.to_owned(),
                })
            }
            Err(_) => {
                pending.reason = Some(TaskCancelReason::ExecutionTimeout);
                Err(WorkerDispatchError::Timeout {
                    worker_id: worker_id.to_owned(),
                })
            }
        }
    }

    pub async fn ext_cancel(
        &self,
        worker_id: &str,
        cancel: ExtCancel,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(worker_id, &PlatformToWorkerMessage::ExtCancel(cancel))
    }
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
