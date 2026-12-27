use super::*;

// 冻结预留时的策略和身份，避免重连、策略更换或迟到的断开回收新代次。
struct Reservation {
    policy: Arc<dyn WorkerAdmissionPolicy>,
    request: WorkerAdmissionRequest,
    connection_epoch: u64,
    acknowledged: bool,
}

impl Reservation {
    async fn release(&self) -> anyhow::Result<()> {
        let result = if self.acknowledged {
            self.policy
                .disconnect(&self.request, self.connection_epoch)
                .await
        } else {
            self.policy
                .abort(&self.request, self.connection_epoch)
                .await
        };
        if let Err(error) = &result {
            tracing::warn!(worker_id = %self.request.worker_id, connection_epoch = self.connection_epoch, acknowledged = self.acknowledged, %error, "worker admission cleanup failed");
        }
        result
    }
}

#[derive(Default)]
pub(super) struct ConnectionLease {
    reservation: Option<Reservation>,
    // 与租约同生命周期。解除后再排空须分配新代次，使旧的异步空闲检查失效。
    pub(super) drain_generation: Option<u64>,
}

impl ConnectionLease {
    pub(super) fn epoch(&self) -> Option<u64> {
        self.reservation.as_ref().map(|r| r.connection_epoch)
    }
    pub(super) async fn try_release(mut self) -> anyhow::Result<()> {
        let Some(reservation) = &self.reservation else {
            return Ok(());
        };
        let result = reservation.release().await;
        // 已完成的失败由宿主对账；只有 future 被取消时才让 Drop 补做清理。
        self.reservation = None;
        result
    }

    pub(super) async fn release(self) {
        // 后台退出没有管理请求可接收错误；Reservation 已记录代次与失败原因。
        drop(self.try_release().await);
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        // 握手或清理 future 被取消时仍须通知原策略。正常路径显式等待清理。
        if let Some(reservation) = self.reservation.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(async move { reservation.release().await });
                }
                Err(error) => tracing::warn!(%error, "worker admission cleanup unavailable"),
            }
        }
    }
}

// 只冻结旧连接的派发，保留在途任务和返回通道。失败或取消时仅解冻原连接。
struct DispatchPause<'a> {
    registry: &'a WorkerControlPlane,
    worker_id: &'a str,
    conn_id: u64,
}

impl Drop for DispatchPause<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self
            .registry
            .state
            .write()
            .workers
            .get_mut(self.worker_id)
            .and_then(|slot| slot.active_conn.as_mut())
            && conn.conn_id == self.conn_id
        {
            conn.paused = false;
        }
    }
}

// 已发布的连接如果在握手回包或读循环中被取消，不能等到下一次重连才释放代次。
struct PublishedConnection<'a> {
    registry: &'a WorkerControlPlane,
    worker_id: &'a str,
    conn_id: u64,
}

impl Drop for PublishedConnection<'_> {
    fn drop(&mut self) {
        if let Some(cleanup) =
            self.registry
                .detach_connection(self.worker_id, self.conn_id, false, None)
        {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(cleanup.finish());
                }
                Err(error) => tracing::warn!(%error, "worker disconnect cleanup unavailable"),
            }
        }
    }
}

struct OfflineCleanup {
    worker_id: String,
    runtime_id: RuntimeId,
    lease: ConnectionLease,
    registry: crate::seams::WorkerExtensionRegistry,
}

impl OfflineCleanup {
    async fn finish(self) {
        let epoch = self.lease.epoch();
        self.lease.release().await;
        if let Err(error) = self
            .registry
            .on_worker_disconnected(&self.worker_id, Some(&self.runtime_id), epoch)
            .await
        {
            tracing::warn!(worker_id = %self.worker_id, %error, "extension disconnect cleanup failed");
        }
    }
}

impl WorkerControlPlane {
    async fn read_initial_hello(
        &self,
        sink: &mut dyn ControlFrameSink,
        source: &mut dyn ControlFrameSource,
    ) -> anyhow::Result<Option<Hello>> {
        let deadline = tokio::time::Instant::now() + self.config.hello_timeout;
        loop {
            if self.shutdown.is_cancelled() {
                send_shutdown_going_away(sink).await;
                return Ok(None);
            }
            let next_frame = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    send_shutdown_going_away(sink).await;
                    return Ok(None);
                }
                res = tokio::time::timeout_at(deadline, source.recv()) => res,
            };
            let frame = match next_frame {
                Ok(Ok(Some(frame))) => frame,
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(ControlTransportError::MessageTooBig)) => {
                    let _ = sink
                        .close(Some(ControlCloseFrame {
                            code: 1009,
                            reason: "control frame exceeds 8 MiB limit".to_owned(),
                        }))
                        .await;
                    return Ok(None);
                }
                Ok(Err(ControlTransportError::Io(_))) => return Ok(None),
                Err(_) => {
                    let _ = self
                        .send_hello_rejection(
                            sink,
                            HelloRejectCode::InvalidHello,
                            "timed out waiting for hello handshake".to_owned(),
                            true,
                        )
                        .await;
                    return Ok(None);
                }
            };

            match frame {
                ControlFrame::Ping(payload) => {
                    if sink.send(ControlFrame::Pong(payload)).await.is_err() {
                        return Ok(None);
                    }
                }
                ControlFrame::Pong(_) => {}
                ControlFrame::Binary(_) => {
                    let _ = self
                        .send_hello_rejection(
                            sink,
                            HelloRejectCode::InvalidHello,
                            "control channel requires UTF-8 JSON text frames".to_owned(),
                            false,
                        )
                        .await;
                    let _ = sink
                        .close(Some(ControlCloseFrame {
                            code: 1003,
                            reason: "binary frames unsupported on control plane".to_owned(),
                        }))
                        .await;
                    return Ok(None);
                }
                ControlFrame::Close(_) => {
                    let _ = sink.close(None).await;
                    return Ok(None);
                }
                ControlFrame::Text(text) => match decode_worker_message(&text) {
                    Ok(WorkerToPlatformMessage::Hello(hello)) => return Ok(Some(*hello)),
                    Ok(_) => {
                        let _ = self
                            .send_hello_rejection(
                                sink,
                                HelloRejectCode::InvalidHello,
                                "first control frame must be hello".to_owned(),
                                false,
                            )
                            .await;
                        return Ok(None);
                    }
                    Err(err) => {
                        if let stravia_worker_contract::ControlFrameError::FrameTooLarge {
                            ..
                        } = err
                        {
                            let _ = sink
                                .close(Some(ControlCloseFrame {
                                    code: 1009,
                                    reason: "hello frame exceeds 8 MiB limit".to_owned(),
                                }))
                                .await;
                        } else {
                            let _ = self
                                .send_hello_rejection(
                                    sink,
                                    HelloRejectCode::InvalidHello,
                                    format!("invalid hello payload: {err}"),
                                    false,
                                )
                                .await;
                        }
                        return Ok(None);
                    }
                },
            }
        }
    }

    async fn send_hello_rejection(
        &self,
        sink: &mut dyn ControlFrameSink,
        code: HelloRejectCode,
        message: String,
        retryable: bool,
    ) -> anyhow::Result<()> {
        let ack = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Rejected {
            code,
            message: message.clone(),
            platform_protocol_version: ProtocolVersion::CURRENT,
            retryable,
        }));
        let encoded = encode_platform_message(&ack)?;
        let _ = sink.send(ControlFrame::Text(encoded)).await;
        let _ = sink
            .close(Some(ControlCloseFrame {
                code: close_code_for_reject(code),
                reason: truncate_close_reason(&message),
            }))
            .await;
        Ok(())
    }

    // 在第一个 await 之前完成摘除、发布状态并交出宽限定时器，取消不会留下无人回收的槽位。
    fn detach_connection(
        &self,
        worker_id: &str,
        conn_id: u64,
        allow_grace: bool,
        pending: Option<&mut Option<WorkerTelemetryBucketRecord>>,
    ) -> Option<OfflineCleanup> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut guard = self.state.write();
        let slot = guard.workers.get_mut(worker_id)?;
        let conn = slot.active_conn.take_if(|c| c.conn_id == conn_id)?;
        slot.disconnected_at_ms = Some(now_ms);
        slot.capability_slots.clear();
        slot.capacity_version = slot.capacity_version.wrapping_add(1);
        slot.telemetry = None;
        // 取消路径不能等待写入，保留未刷盘增量供后续扫描。
        if let Some(pending) = pending {
            *pending = slot.pending_telemetry_bucket.take();
        }
        let mut drained = None;
        let cleanup = if allow_grace
            && !self.shutdown.is_cancelled()
            && !self.config.reconnect_grace.is_zero()
        {
            let grace_token = self.alloc_id();
            let (cancel_tx, grace_rx) = oneshot::channel();
            let duration = self.config.reconnect_grace;
            slot.connection_state = WorkerRuntimeConnectionState::ReconnectingGrace;
            slot.grace_expires_at_ms = Some(
                now_ms.saturating_add(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)),
            );
            slot.grace_state = Some(GraceState {
                grace_token,
                runtime_id: conn.runtime_id.clone(),
                cancel_tx: Some(cancel_tx),
            });
            slot.abort_short_lived_rpcs();
            self.spawn_grace_expiry_task(
                worker_id.to_owned(),
                grace_token,
                conn.runtime_id.clone(),
                duration,
                grace_rx,
            );
            None
        } else {
            slot.connection_state = WorkerRuntimeConnectionState::Offline;
            slot.grace_expires_at_ms = None;
            drained = Some(slot.drain_all_execution_waiters());
            Some(OfflineCleanup {
                worker_id: worker_id.to_owned(),
                runtime_id: conn.runtime_id.clone(),
                lease: std::mem::take(&mut slot.lease),
                registry: self.seams.extension_registry.read().clone(),
            })
        };
        self.emit_event(WorkerEvent::WorkerState {
            worker_id: worker_id.to_owned(),
            connection_state: slot.connection_state,
            admin_state: Some(slot.admin_state),
            runtime_id: Some(conn.runtime_id),
            timestamp_ms: now_ms,
        });
        self.emit_capacity_change(
            worker_id,
            slot.connection_state,
            Vec::new(),
            slot.available_capabilities.clone(),
            now_ms,
        );
        if drained.as_ref().is_some_and(|d| !d.tasks.is_empty()) {
            self.emit_event(WorkerEvent::WorkerTasksChanged {
                worker_id: worker_id.to_owned(),
                active_task_ids: Vec::new(),
                timestamp_ms: now_ms,
            });
        }
        drop(guard);
        if let Some(drained) = drained {
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "worker disconnected without reconnect grace",
            );
            drained.fail_all(&err, &err);
        }
        cleanup
    }

    async fn handle_connection_exit(&self, worker_id: &str, conn_id: u64, allow_grace: bool) {
        let mut pending = None;
        if let Some(cleanup) =
            self.detach_connection(worker_id, conn_id, allow_grace, Some(&mut pending))
        {
            cleanup.finish().await;
        }
        if let Some(bucket) = pending {
            self.persist_telemetry_bucket(bucket).await;
        }
    }

    fn spawn_grace_expiry_task(
        &self,
        worker_id: String,
        grace_token: u64,
        runtime_id: RuntimeId,
        grace_duration: Duration,
        grace_rx: oneshot::Receiver<()>,
    ) {
        let state = Arc::clone(&self.state);
        let seams = self.seams.clone();
        let event_tx = self.event_tx.clone();
        let capacity_tx = self.capacity_tx.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = grace_rx => return,
                _ = shutdown.cancelled() => {},
                _ = tokio::time::sleep(grace_duration) => {}
            }
            let now_ms = chrono::Utc::now().timestamp_millis();
            let extracted = {
                let mut guard = state.write();
                let Some(slot) = guard.workers.get_mut(&worker_id) else {
                    return;
                };
                if slot
                    .grace_state
                    .as_ref()
                    .is_none_or(|g| g.grace_token != grace_token)
                {
                    return;
                }
                if slot.active_conn.is_some() {
                    slot.grace_state = None;
                    return;
                }
                slot.grace_state = None;
                slot.connection_state = WorkerRuntimeConnectionState::Offline;
                slot.grace_expires_at_ms = None;
                slot.capability_slots.clear();
                slot.telemetry = None;
                let drained = slot.drain_all_execution_waiters();
                (
                    slot.admin_state,
                    slot.available_capabilities.clone(),
                    drained,
                    std::mem::take(&mut slot.lease),
                )
            };

            let (admin_state, avail, drained, lease) = extracted;
            let epoch = lease.epoch();
            lease.release().await;
            let had_tasks = !drained.tasks.is_empty();
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "worker reconnect grace window expired",
            );
            drained.fail_all(&err, &err);

            let registry = seams.extension_registry.read().clone();
            if let Err(error) = registry
                .on_worker_disconnected(&worker_id, Some(&runtime_id), epoch)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension grace expiry cleanup failed");
            }

            let _ = event_tx.send(WorkerEvent::WorkerState {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(admin_state),
                runtime_id: Some(runtime_id),
                timestamp_ms: now_ms,
            });
            let _ = capacity_tx.send(WorkerCapacityChanged {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                capability_slots: Vec::new(),
                available_capabilities: avail,
                timestamp_ms: now_ms,
            });
            if had_tasks {
                let _ = event_tx.send(WorkerEvent::WorkerTasksChanged {
                    worker_id,
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        });
    }
    pub async fn serve_connection(
        &self,
        auth: AuthenticatedWorker,
        stream: WorkerControlStream,
    ) -> anyhow::Result<()> {
        let worker_id = auth.worker.id.clone();
        let WorkerControlStream {
            mut sink,
            mut source,
        } = stream;

        // Step 1: Wait for Hello within hello_timeout.
        let Some(hello) = self.read_initial_hello(&mut *sink, &mut *source).await? else {
            return Ok(());
        };

        // Step 2: Phase 2 admission under exclusive admission lock so concurrent
        // Hellos cannot race past the quota policy.
        let conn_id = self.alloc_id();
        let (outbound_tx, outbound_rx) = mpsc::channel(self.config.outbound_queue_capacity.max(1));
        let (close_signal_tx, close_signal_rx) = watch::channel(None);

        let _published;
        let admitted = {
            let _adm_guard = self.admission_lock.lock().await;

            if self.shutdown.is_cancelled() {
                drop(_adm_guard);
                send_shutdown_going_away(&mut *sink).await;
                return Ok(());
            }

            if hello.runtime_id.as_str().trim().is_empty()
                || hello.worker_software_version.trim().is_empty()
            {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::InvalidHello,
                        "hello requires non-empty runtime_id and worker_software_version"
                            .to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            }

            if has_duplicate_models(&hello.snapshot.models) {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::InvalidHello,
                        "hello snapshot contains duplicate (engine_id, model_id)".to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            }

            let negotiated = match negotiate_protocol(
                ProtocolVersion::CURRENT,
                &self.config.supported_features,
                hello.protocol_version,
                &hello.supported_features,
            ) {
                Ok(n) => n,
                Err(err) => {
                    drop(_adm_guard);
                    let _ = self
                        .send_hello_rejection(
                            &mut *sink,
                            HelloRejectCode::ProtocolVersionMismatch,
                            err.to_string(),
                            false,
                        )
                        .await;
                    return Ok(());
                }
            };

            let Some(fresh_worker) = self.storage.workers().get_worker(&worker_id).await? else {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(
                        &mut *sink,
                        HelloRejectCode::WorkerRevoked,
                        "worker does not exist".to_owned(),
                        false,
                    )
                    .await;
                return Ok(());
            };

            let other_online_worker_count = {
                let guard = self.state.read();
                guard
                    .workers
                    .values()
                    .filter(|slot| {
                        slot.worker_id != worker_id && slot.connection_state.occupies_quota_slot()
                    })
                    .count()
            };

            let admission_policy = Arc::clone(self.seams.admission_policy.load().as_ref());
            let adm_req = WorkerAdmissionRequest {
                worker_id: worker_id.clone(),
                deployment_mode: fresh_worker.deployment_mode,
                admin_state: fresh_worker.admin_state,
                other_online_worker_count,
                runtime_id: hello.runtime_id.clone(),
            };
            if let Err(rej) = admission_policy.evaluate_connect(&adm_req).await {
                drop(_adm_guard);
                let _ = self
                    .send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                    .await;
                return Ok(());
            }

            let mut lease = match admission_policy.reserve(&adm_req).await {
                Ok(epoch) => ConnectionLease {
                    reservation: epoch.map(|connection_epoch| Reservation {
                        policy: admission_policy,
                        request: adm_req,
                        connection_epoch,
                        acknowledged: false,
                    }),
                    drain_generation: None,
                },
                Err(rej) => {
                    drop(_adm_guard);
                    self.send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                        .await?;
                    return Ok(());
                }
            };

            let next_generation = {
                let guard = self.state.read();
                guard
                    .workers
                    .get(&worker_id)
                    .map(|s| s.entitlement_generation + 1)
                    .unwrap_or(1)
            };

            let entitlement_provider = Arc::clone(self.seams.entitlement_provider.load().as_ref());
            let ent_ctx = WorkerEntitlementContext {
                worker: &fresh_worker,
                instance_id: &self.instance_id,
            };
            let entitlement = match entitlement_provider
                .build_effective_bundle(&ent_ctx, next_generation)
                .await
            {
                Ok(bundle) => bundle,
                Err(err) => {
                    lease.release().await;
                    drop(_adm_guard);
                    let _ = self
                        .send_hello_rejection(
                            &mut *sink,
                            HelloRejectCode::EntitlementConflict,
                            format!("entitlement resolution failed: {err}"),
                            false,
                        )
                        .await;
                    return Ok(());
                }
            };

            let db_downloads = match self
                .storage
                .workers()
                .list_download_jobs(Some(&worker_id), None)
                .await
            {
                Ok(jobs) => jobs,
                Err(error) => {
                    lease.release().await;
                    return Err(error);
                }
            };
            let pause = if lease.reservation.is_some() {
                let mut guard = self.state.write();
                guard
                    .workers
                    .get_mut(&worker_id)
                    .and_then(|slot| slot.active_conn.as_mut())
                    .map(|conn| {
                        conn.paused = true;
                        DispatchPause {
                            registry: self,
                            worker_id: &worker_id,
                            conn_id: conn.conn_id,
                        }
                    })
            } else {
                None
            };
            if let Some(reservation) = &mut lease.reservation
                && let Err(rej) = reservation
                    .policy
                    .commit(&reservation.request, reservation.connection_epoch)
                    .await
            {
                lease.release().await;
                drop(pause);
                drop(_adm_guard);
                self.send_hello_rejection(&mut *sink, rej.code, rej.message, rej.retryable)
                    .await?;
                return Ok(());
            }
            let now_ms = chrono::Utc::now().timestamp_millis();

            // 停机与发布必须在同一把状态锁内排序；闭包外才可等待清理和网络 I/O。
            let publish = || {
                let mut guard = self.state.write();
                if guard.closing || self.shutdown.is_cancelled() {
                    return None;
                }
                let slot = guard
                    .workers
                    .entry(worker_id.clone())
                    .or_insert_with(|| WorkerSlotState::new(&fresh_worker));

                let old_conn = slot.active_conn.take();
                let old_lease = std::mem::replace(&mut slot.lease, std::mem::take(&mut lease));
                let old_grace = slot.grace_state.take();
                let old_grace_runtime = old_grace.as_ref().map(|g| g.runtime_id.clone());
                if let Some(mut grace) = old_grace
                    && let Some(cancel_tx) = grace.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }

                let active_prev_runtime = old_conn
                    .as_ref()
                    .map(|c| c.runtime_id.clone())
                    .or(old_grace_runtime.clone());
                let same_runtime = active_prev_runtime.as_ref() == Some(&hello.runtime_id);

                let mut reconcile = ReconcileDirectives::default();
                let mut post_hello_messages = Vec::<PlatformToWorkerMessage>::new();
                let mut stale_waiters = None;
                let mut missing_tasks = Vec::new();

                if same_runtime {
                    slot.abort_short_lived_rpcs();

                    let reported_active: HashSet<TaskId> =
                        hello.active_task_ids.iter().cloned().collect();
                    let reported_completed: HashSet<TaskId> =
                        hello.completed_unacked_task_ids.iter().cloned().collect();

                    for tid in &hello.completed_unacked_task_ids {
                        if slot.in_flight_tasks.contains_key(tid) {
                            reconcile.resend_completed_task_ids.push(tid.clone());
                        } else {
                            post_hello_messages.push(PlatformToWorkerMessage::TaskAck(TaskAck {
                                task_id: tid.clone(),
                            }));
                        }
                    }
                    for tid in &hello.active_task_ids {
                        if slot.in_flight_tasks.get(tid).is_some_and(|task| {
                            !task.cancel_requested && !task.finished_tx.is_closed()
                        }) {
                            reconcile.retain_task_ids.push(tid.clone());
                        } else {
                            reconcile.cancel_task_ids.push(tid.clone());
                        }
                    }
                    let orphan_keys: Vec<TaskId> = slot
                        .in_flight_tasks
                        .keys()
                        .filter(|tid| {
                            !reported_active.contains(*tid) && !reported_completed.contains(*tid)
                        })
                        .cloned()
                        .collect();
                    for tid in orphan_keys {
                        if let Some(entry) = slot.in_flight_tasks.remove(&tid) {
                            missing_tasks.push((tid, entry));
                        }
                    }
                } else {
                    stale_waiters = Some(slot.drain_all_execution_waiters());
                    reconcile.cancel_task_ids = hello.active_task_ids.clone();
                    for tid in &hello.completed_unacked_task_ids {
                        post_hello_messages.push(PlatformToWorkerMessage::TaskAck(TaskAck {
                            task_id: tid.clone(),
                        }));
                    }
                }

                // Reconcile downloads against persisted worker_download_jobs.
                reconcile_downloads(
                    &hello.active_download_jobs,
                    &db_downloads,
                    text_negotiated(&negotiated),
                    &mut reconcile,
                    &mut post_hello_messages,
                );
                slot.active_download_jobs = reconcile
                    .resume_download_job_ids
                    .iter()
                    .chain(reconcile.resend_completed_download_job_ids.iter())
                    .cloned()
                    .collect();

                if same_runtime && old_lease.drain_generation.is_some() {
                    slot.lease.drain_generation = Some(self.alloc_id());
                }
                slot.admin_state = fresh_worker.admin_state;
                if slot.is_draining() {
                    post_hello_messages.push(PlatformToWorkerMessage::DrainNotice(DrainNotice {
                        draining: true,
                        reason: Some(if fresh_worker.admin_state == WorkerAdminState::Draining {
                            "worker is in persistent draining state".to_owned()
                        } else {
                            "worker is draining".to_owned()
                        }),
                    }));
                }

                slot.connection_state = WorkerRuntimeConnectionState::Online;
                slot.active_conn = Some(ActiveConnectionHandle {
                    conn_id,
                    paused: false,
                    runtime_id: hello.runtime_id.clone(),
                    outbound_tx,
                    close_signal_tx,
                });
                slot.last_runtime_id = Some(hello.runtime_id.clone());
                slot.worker_software_version = Some(hello.worker_software_version.clone());
                slot.negotiated_protocol = Some(negotiated.clone());
                slot.entitlement = Some(entitlement.clone());
                slot.entitlement_generation = entitlement.generation;
                slot.hardware_snapshot = Some(hello.snapshot.hardware.clone());
                slot.runtime_snapshot = Some(hello.snapshot.runtime.clone());
                slot.models = hello.snapshot.models.clone();
                slot.capability_slots = hello.snapshot.capability_slots.clone();
                slot.capacity_version = slot.capacity_version.wrapping_add(1);
                slot.available_capabilities = hello.snapshot.available_capabilities.clone();
                slot.telemetry = None;
                slot.last_heartbeat_seq = None;
                slot.last_capacity_seq = None;
                slot.last_inventory_seq = None;
                slot.connected_at_ms = Some(now_ms);
                slot.grace_expires_at_ms = None;
                slot.last_seen_at_ms = Some(now_ms);

                let mut active_ids: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
                active_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));

                let hello_sample = WorkerTelemetrySample::from_hello(
                    now_ms,
                    &hello.snapshot.hardware,
                    &hello.snapshot.capability_slots,
                    active_ids.len(),
                );
                let hello_flush_bucket = slot.record_telemetry_sample(hello_sample);

                Some((
                    old_conn,
                    old_lease,
                    if !same_runtime {
                        active_prev_runtime
                    } else {
                        None
                    },
                    (stale_waiters, missing_tasks),
                    reconcile,
                    post_hello_messages,
                    active_ids,
                    hello_flush_bucket,
                ))
            };
            let Some((
                old_conn,
                old_lease,
                old_grace_runtime,
                stale_waiters,
                mut reconcile,
                post_hello_messages,
                active_task_ids_snapshot,
                hello_flush_bucket,
            )) = publish()
            else {
                lease.release().await;
                drop(pause);
                drop(_adm_guard);
                send_shutdown_going_away(&mut *sink).await;
                return Ok(());
            };
            drop(pause);
            _published = PublishedConnection {
                registry: self,
                worker_id: &worker_id,
                conn_id,
            };

            if let Some(bucket) = hello_flush_bucket {
                self.persist_telemetry_bucket(bucket).await;
            }

            // Outside lock: terminate superseded link, fail stale tasks, notify extension handlers.
            if let Some(old) = old_conn {
                let _ = old.close_signal_tx.send(Some((
                    1000,
                    "superseded by newer connection for same worker_id".to_owned(),
                )));
            }
            let old_epoch = old_lease.epoch();
            old_lease.release().await;
            let (stale_waiters_opt, missing_tasks) = stale_waiters;
            if let Some(stale) = stale_waiters_opt {
                let crash_err = TaskError::new(
                    TaskErrorCode::EngineCrashed,
                    "worker reconnected with new runtime_id before task completed",
                );
                stale.fail_all(&crash_err, &crash_err);
            }
            for (_, entry) in missing_tasks {
                let _ = entry.finished_tx.send(TaskOutcome::Failed {
                    error: TaskError::new(
                        TaskErrorCode::EngineCrashed,
                        "task absent from worker reconnect snapshot",
                    ),
                });
            }

            let ext_registry = self.seams.extension_registry.read().clone();
            if let Some(prev_rt) = old_grace_runtime
                && let Err(error) = ext_registry
                    .on_worker_disconnected(&worker_id, Some(&prev_rt), old_epoch)
                    .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension disconnect hook failed on runtime change");
            }

            if !ext_registry.is_empty() || !hello.active_ext_sessions.is_empty() {
                let ext_ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.clone(),
                    runtime_id: hello.runtime_id.clone(),
                };
                match ext_registry
                    .reconcile_sessions(&ext_ctx, &hello.active_ext_sessions)
                    .await
                {
                    Ok(decision) => {
                        reconcile.retain_ext_sessions = decision.retain_session_ids;
                        reconcile.terminate_ext_sessions = decision.terminate_session_ids;
                    }
                    Err(error) => {
                        tracing::warn!(worker_id = %worker_id, error = ?error, "extension session reconciliation failed; terminating reported sessions");
                        reconcile.terminate_ext_sessions = hello
                            .active_ext_sessions
                            .iter()
                            .map(|s| s.session_id.clone())
                            .collect();
                    }
                }
            }

            // Persist snapshots & worker_models before completing handshake ack.
            if let Err(error) = self
                .storage
                .workers()
                .update_worker_snapshots(
                    &worker_id,
                    Some(&hello.snapshot.hardware),
                    Some(&hello.snapshot.runtime),
                    Some(now_ms),
                )
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist worker snapshots on hello");
            }
            let reported = to_reported_models(&hello.snapshot.models, now_ms);
            if let Err(error) = self
                .storage
                .workers()
                .sync_worker_models(&worker_id, &reported, now_ms)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "failed to sync worker models on hello");
            }

            let ack = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Accepted {
                negotiated_minor: negotiated.negotiated_minor,
                enabled_features: negotiated.enabled_features,
                instance_id: InstanceId::new(self.instance_id.as_ref()),
                platform_process_id: self.platform_process_id.clone(),
                entitlement: Box::new(entitlement),
                reconcile: Box::new(reconcile),
            }));
            let ack_text = encode_platform_message(&ack)?;

            (
                ack_text,
                post_hello_messages,
                fresh_worker.admin_state,
                hello.runtime_id.clone(),
                hello.snapshot.models,
                hello.snapshot.capability_slots,
                hello.snapshot.available_capabilities,
                active_task_ids_snapshot,
                now_ms,
            )
        };

        let (
            ack_text,
            post_hello_messages,
            admin_state,
            runtime_id,
            models,
            capability_slots,
            available_capabilities,
            active_task_ids_snapshot,
            now_ms,
        ) = admitted;

        // Release `admission_lock` before performing WebSocket network I/O.
        if let Err(error) = sink.send(ControlFrame::Text(ack_text)).await {
            tracing::debug!(worker_id = %worker_id, error = ?error, "failed to write hello_ack");
            self.handle_connection_exit(&worker_id, conn_id, false)
                .await;
            return Ok(());
        }
        {
            let mut state = self.state.write();
            let Some(slot) = state.workers.get_mut(&worker_id) else {
                return Ok(());
            };
            if slot.active_conn.as_ref().map(|c| c.conn_id) != Some(conn_id) {
                return Ok(());
            }
            if let Some(reservation) = &mut slot.lease.reservation {
                reservation.acknowledged = true;
            }
        }

        for post_msg in post_hello_messages {
            if let Ok(text) = encode_platform_message(&post_msg)
                && sink.send(ControlFrame::Text(text)).await.is_err()
            {
                self.handle_connection_exit(&worker_id, conn_id, true).await;
                return Ok(());
            }
        }

        {
            let state = self.state.read();
            if state.closing
                || self.shutdown.is_cancelled()
                || state
                    .workers
                    .get(&worker_id)
                    .and_then(|s| s.active_conn.as_ref())
                    .map(|c| c.conn_id)
                    != Some(conn_id)
            {
                return Ok(());
            }
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Online,
                admin_state: Some(admin_state),
                runtime_id: Some(runtime_id.clone()),
                timestamp_ms: now_ms,
            });
            self.emit_event(WorkerEvent::WorkerModelsChanged {
                worker_id: worker_id.clone(),
                models,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                &worker_id,
                WorkerRuntimeConnectionState::Online,
                capability_slots,
                available_capabilities,
                now_ms,
            );
            self.emit_event(WorkerEvent::WorkerTasksChanged {
                worker_id: worker_id.clone(),
                active_task_ids: active_task_ids_snapshot,
                timestamp_ms: now_ms,
            });
        }

        // Step 3: Steady-state reader + writer loop with heartbeat and close-signal handling.
        let internal_outbound_tx = close_signal_tx_clone_for_loop(&self.state, &worker_id, conn_id);
        let mut writer_handle = tokio::spawn(run_writer(
            sink,
            outbound_rx,
            close_signal_rx,
            self.shutdown.clone(),
        ));

        let mut heartbeat_seq: u64 = 0;
        let hb_interval = self
            .config
            .heartbeat_interval
            .max(Duration::from_millis(10));
        let hb_timeout = self.config.heartbeat_timeout.max(Duration::from_millis(20));
        let mut hb_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + hb_interval, hb_interval);
        hb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_inbound = tokio::time::Instant::now();
        let inactivity_sleep = tokio::time::sleep(hb_timeout);
        tokio::pin!(inactivity_sleep);

        let mut writer_finished = false;
        let reader_exit: LoopExitReason = loop {
            inactivity_sleep.as_mut().reset(last_inbound + hb_timeout);

            tokio::select! {
                biased;
                res = &mut writer_handle => {
                    writer_finished = true;
                    break check_writer_join(res, false, &worker_id, conn_id);
                }
                _ = &mut inactivity_sleep => {
                    break LoopExitReason::HeartbeatTimeout;
                }
                _ = hb_tick.tick() => {
                    heartbeat_seq = heartbeat_seq.saturating_add(1);
                    if let Some(tx) = &internal_outbound_tx {
                        let hb = PlatformToWorkerMessage::Heartbeat(Heartbeat {
                            seq: heartbeat_seq,
                            telemetry: None,
                        });
                        if let Ok(encoded) = encode_platform_message(&hb)
                            && (tx.try_send(OutboundCommand::Ping(Bytes::new())).is_err()
                                || tx.try_send(OutboundCommand::Frame(encoded)).is_err())
                        {
                            break LoopExitReason::ProtocolViolation {
                                code: 1008,
                                reason: "outbound control queue overflow during heartbeat"
                                    .to_owned(),
                            };
                        }
                    }
                }
                frame_res = source.recv() => {
                    match frame_res {
                        Ok(Some(frame)) => {
                            last_inbound = tokio::time::Instant::now();
                            match frame {
                                ControlFrame::Ping(payload) => {
                                    if let Some(tx) = &internal_outbound_tx {
                                        let _ = tx.try_send(OutboundCommand::Pong(payload));
                                    }
                                }
                                ControlFrame::Pong(_) => {}
                                ControlFrame::Binary(_) => {
                                    break LoopExitReason::ProtocolViolation {
                                        code: 1003,
                                        reason: "binary frames unsupported on control plane".to_owned(),
                                    };
                                }
                                ControlFrame::Close(_) => {
                                    break LoopExitReason::ClientClosed;
                                }
                                ControlFrame::Text(text) => {
                                    match decode_worker_message(&text) {
                                        Ok(parsed) => {
                                            if let Err(viol) = self.handle_inbound_message(&worker_id, &runtime_id, parsed).await {
                                                break viol;
                                            }
                                        }
                                        Err(stravia_worker_contract::ControlFrameError::FrameTooLarge { .. }) => {
                                            break LoopExitReason::ProtocolViolation {
                                                code: 1009,
                                                reason: "control frame exceeds 8 MiB limit".to_owned(),
                                            };
                                        }
                                        Err(err) => {
                                            break LoopExitReason::ProtocolViolation {
                                                code: 1002,
                                                reason: format!("invalid worker control frame: {err}"),
                                            };
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => break LoopExitReason::ClientClosed,
                        Err(ControlTransportError::MessageTooBig) => {
                            break LoopExitReason::ProtocolViolation {
                                code: 1009,
                                reason: "control frame exceeds 8 MiB limit".to_owned(),
                            };
                        }
                        Err(ControlTransportError::Io(_)) => {
                            break LoopExitReason::IoError;
                        }
                    }
                }
            }
        };

        if !writer_finished {
            finish_writer(writer_handle, reader_exit, &self.state, &worker_id, conn_id).await;
        }

        self.handle_connection_exit(&worker_id, conn_id, true).await;
        Ok(())
    }
}

fn close_code_for_reject(code: HelloRejectCode) -> u16 {
    match code {
        HelloRejectCode::ProtocolVersionMismatch | HelloRejectCode::InvalidHello => 1002,
        HelloRejectCode::WorkerDisabled
        | HelloRejectCode::WorkerRevoked
        | HelloRejectCode::WorkerQuotaExceeded
        | HelloRejectCode::EntitlementConflict
        | HelloRejectCode::Unknown => 1008,
        HelloRejectCode::ServerBusy => 1013,
    }
}
