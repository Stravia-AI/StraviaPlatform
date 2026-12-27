use super::*;
use crate::seams::WorkerExtensionContext;

impl WorkerSlotState {
    pub(super) fn is_draining(&self) -> bool {
        self.admin_state == WorkerAdminState::Draining || self.lease.drain_generation.is_some()
    }

    pub(super) fn check_runtime_drain(&self) -> Result<(), WorkerDispatchError> {
        if self.lease.drain_generation.is_some() {
            return Err(WorkerDispatchError::WorkerDraining {
                worker_id: self.worker_id.clone(),
            });
        }
        Ok(())
    }

    fn busy(&self) -> bool {
        !self.in_flight_tasks.is_empty()
            || !self.active_component_jobs.is_empty()
            || !self.active_download_jobs.is_empty()
            || !self.pending_ext_requests.is_empty()
    }

    fn enqueue_drain(
        &self,
        draining: bool,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        let frame = encode_dispatch(&PlatformToWorkerMessage::DrainNotice(DrainNotice {
            draining,
            reason,
        }))?;
        self.enqueue(frame, false)
    }
}

impl WorkerControlPlane {
    pub fn notify_worker_state_updated(&self, worker: &WorkerRecord) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let event = {
            let mut guard = self.state.write();
            if let Some(slot) = guard.workers.get_mut(&worker.id) {
                slot.admin_state = worker.admin_state;
                Some(WorkerEvent::WorkerState {
                    worker_id: worker.id.clone(),
                    connection_state: slot.connection_state,
                    admin_state: Some(worker.admin_state),
                    runtime_id: slot.last_runtime_id.clone(),
                    timestamp_ms: now_ms,
                })
            } else {
                Some(WorkerEvent::WorkerState {
                    worker_id: worker.id.clone(),
                    connection_state: WorkerRuntimeConnectionState::Offline,
                    admin_state: Some(worker.admin_state),
                    runtime_id: None,
                    timestamp_ms: now_ms,
                })
            }
        };
        if let Some(ev) = event {
            self.emit_event(ev);
        }
    }

    pub async fn push_entitlement_update(
        &self,
        worker_id: &str,
    ) -> Result<EffectiveEntitlementBundle, WorkerDispatchError> {
        // 在任何异步读取之前固定连接和当前推送版本，纯内存连接同样以 conn_id 防 ABA。
        let stamp = |slot: &WorkerSlotState| {
            (
                slot.active_conn.as_ref().map(|c| c.conn_id),
                slot.lease.epoch(),
                slot.entitlement_generation,
            )
        };
        let expected =
            {
                let guard = self.state.read();
                let slot = guard.workers.get(worker_id).ok_or_else(|| {
                    WorkerDispatchError::WorkerOffline {
                        worker_id: worker_id.to_owned(),
                    }
                })?;
                if !slot.connection_state.is_online() {
                    return Err(err_for_state(worker_id, slot.connection_state));
                }
                stamp(slot)
            };
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(|e| WorkerDispatchError::Internal(e.to_string()))?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        let generation = expected.2 + 1;

        let entitlement_provider = Arc::clone(self.seams.entitlement_provider.load().as_ref());
        let ent_ctx = WorkerEntitlementContext {
            worker: &worker,
            instance_id: &self.instance_id,
        };
        let bundle = entitlement_provider
            .build_effective_bundle(&ent_ctx, generation)
            .await
            .map_err(|e| WorkerDispatchError::Internal(e.to_string()))?;
        let encoded = encode_dispatch(&PlatformToWorkerMessage::EntitlementUpdate(Box::new(
            EntitlementUpdate {
                entitlement: bundle.clone(),
            },
        )))?;

        {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.connection_state != WorkerRuntimeConnectionState::Online {
                return Err(err_for_state(worker_id, slot.connection_state));
            }
            if stamp(slot) != expected {
                return Err(WorkerDispatchError::Disconnected {
                    worker_id: worker_id.to_owned(),
                });
            }
            slot.enqueue(encoded, false)?;
            slot.admin_state = worker.admin_state;
            slot.entitlement = Some(bundle.clone());
            slot.entitlement_generation = bundle.generation;
        }
        Ok(bundle)
    }

    pub async fn send_drain_notice(
        &self,
        worker_id: &str,
        draining: bool,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(WorkerDispatchError::storage)?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        if matches!(
            worker.admin_state,
            WorkerAdminState::Disabled | WorkerAdminState::Revoked
        ) {
            return Err(WorkerDispatchError::WorkerNotActive {
                worker_id: worker_id.to_owned(),
                admin_state: worker.admin_state,
            });
        }

        let target_state = if draining {
            WorkerAdminState::Draining
        } else if worker.admin_state == WorkerAdminState::Draining {
            WorkerAdminState::Active
        } else {
            worker.admin_state
        };

        let updated = if target_state != worker.admin_state {
            self.storage
                .workers()
                .update_worker(
                    worker_id,
                    UpdateWorker {
                        admin_state: Some(target_state),
                        ..Default::default()
                    },
                )
                .await
                .map_err(WorkerDispatchError::storage)?
                .unwrap_or(worker)
        } else {
            worker
        };

        self.notify_worker_state_updated(&updated);

        let state = self.state.read();
        if let Some(slot) = state.workers.get(worker_id)
            && slot.connection_state.is_online()
        {
            slot.enqueue_drain(slot.is_draining(), reason)
                .map_err(|_| WorkerDispatchError::NotificationAfterCommit)?;
        }
        Ok(())
    }

    /// 只改变当前运行时的派发围栏，不写管理员状态。epoch 必须精确匹配（无租约时传 None）。
    /// 通知与派发同锁排序；入队失败时不提交切换。宽限期内由同运行时重连握手同步。
    pub fn set_runtime_drain(
        &self,
        worker_id: &str,
        epoch: Option<u64>,
        draining: bool,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        let mut state = self.state.write();
        let slot = state
            .workers
            .get_mut(worker_id)
            .filter(|s| {
                s.connection_state != WorkerRuntimeConnectionState::Offline
                    && s.lease.epoch() == epoch
            })
            .ok_or_else(|| WorkerDispatchError::Disconnected {
                worker_id: worker_id.to_owned(),
            })?;
        if slot.lease.drain_generation.is_some() == draining {
            return Ok(());
        }
        if slot.connection_state.is_online() && slot.admin_state != WorkerAdminState::Draining {
            slot.enqueue_drain(draining, reason)?;
        }
        slot.lease.drain_generation = draining.then(|| self.alloc_id());
        Ok(())
    }

    /// 扩展登记新会话后、派发前复核；已在途会话仍可继续和清理。
    pub fn is_runtime_draining(&self, worker_id: &str) -> bool {
        self.state
            .read()
            .workers
            .get(worker_id)
            .is_some_and(|slot| slot.lease.drain_generation.is_some())
    }

    /// 仅在排空代次仍有效且核心与扩展均空闲时断开。忙碌、解除或换代返回 false。
    pub async fn disconnect_if_drained(
        &self,
        worker_id: &str,
        epoch: Option<u64>,
        reason: Option<String>,
    ) -> Result<bool, WorkerDispatchError> {
        let (generation, ctx) = {
            let state = self.state.read();
            let Some(slot) = state.workers.get(worker_id) else {
                return Ok(false);
            };
            let (Some(generation), Some(runtime_id)) =
                (slot.lease.drain_generation, slot.last_runtime_id.clone())
            else {
                return Ok(false);
            };
            if slot.lease.epoch() != epoch || slot.busy() {
                return Ok(false);
            }
            (
                generation,
                WorkerExtensionContext {
                    worker_id: worker_id.to_owned(),
                    runtime_id,
                },
            )
        };
        let registry = self.seams.extension_registry.read().clone();
        if registry
            .worker_busy(&ctx)
            .await
            .map_err(|e| WorkerDispatchError::Internal(e.to_string()))?
        {
            return Ok(false);
        }
        self.disconnect_inner(worker_id, reason, |slot| {
            slot.lease.drain_generation == Some(generation)
                && !slot.busy()
                && registry.same_handlers(&self.seams.extension_registry.read())
        })
        .await
    }

    pub async fn disconnect_worker(
        &self,
        worker_id: &str,
        reason: Option<String>,
    ) -> Result<(), WorkerDispatchError> {
        self.disconnect_inner(worker_id, reason, |_| true)
            .await
            .map(|_| ())
    }

    async fn disconnect_inner(
        &self,
        worker_id: &str,
        reason: Option<String>,
        can_disconnect: impl FnOnce(&WorkerSlotState) -> bool,
    ) -> Result<bool, WorkerDispatchError> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let extracted = {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Ok(false);
            };
            if !can_disconnect(slot) {
                return Ok(false);
            }
            let old_conn = slot.active_conn.take();
            let mut old_grace = slot.grace_state.take();
            if let Some(g) = &mut old_grace
                && let Some(tx) = g.cancel_tx.take()
            {
                let _ = tx.send(());
            }
            let runtime_id = old_conn
                .as_ref()
                .map(|c| c.runtime_id.clone())
                .or_else(|| old_grace.map(|g| g.runtime_id));
            slot.connection_state = WorkerRuntimeConnectionState::Offline;
            slot.disconnected_at_ms = Some(now_ms);
            slot.grace_expires_at_ms = None;
            slot.capability_slots.clear();
            slot.telemetry = None;
            let drained = slot.drain_all_execution_waiters();
            (
                old_conn,
                std::mem::take(&mut slot.lease),
                runtime_id,
                drained,
                slot.admin_state,
                slot.available_capabilities.clone(),
            )
        };

        let (old_conn, lease, runtime_id, drained, admin_state, avail) = extracted;
        if let Some(conn) = old_conn {
            let _ = conn.close_signal_tx.send(Some((
                1000,
                reason.unwrap_or_else(|| "disconnected by administrator".to_owned()),
            )));
        }
        let had_tasks = !drained.tasks.is_empty();
        let err = TaskError::new(
            TaskErrorCode::Cancelled,
            "worker disconnected by administrator",
        );
        drained.fail_all(&err, &err);

        let epoch = lease.epoch();
        let mut cleanup = lease.try_release().await;
        if runtime_id.is_some() {
            let registry = self.seams.extension_registry.read().clone();
            if let Err(error) = registry
                .on_worker_disconnected(worker_id, runtime_id.as_ref(), epoch)
                .await
            {
                tracing::warn!(worker_id = %worker_id, error = ?error, "extension disconnect hook failed");
                cleanup = Err(error);
            }
        }

        if runtime_id.is_some() || had_tasks {
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: worker_id.to_owned(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(admin_state),
                runtime_id,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                worker_id,
                WorkerRuntimeConnectionState::Offline,
                Vec::new(),
                avail,
                now_ms,
            );
            if had_tasks {
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: worker_id.to_owned(),
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        }
        cleanup
            .map(|()| true)
            .map_err(|_| WorkerDispatchError::Internal("worker disconnect cleanup failed".into()))
    }

    pub async fn rotate_worker_credential(
        &self,
        worker_id: &str,
        grace_period: Option<Duration>,
    ) -> Result<IssuedWorkerCredential, WorkerDispatchError> {
        let worker = self
            .storage
            .workers()
            .get_worker(worker_id)
            .await
            .map_err(WorkerDispatchError::storage)?
            .ok_or_else(|| WorkerDispatchError::WorkerNotFound {
                worker_id: worker_id.to_owned(),
            })?;

        if worker.deployment_mode == DeploymentMode::ManagedSidecar {
            return Err(WorkerDispatchError::InvalidInput(
                "managed_sidecar worker uses ephemeral bootstrap tokens rather than rotatable swk credentials".to_owned(),
            ));
        }
        if matches!(
            worker.admin_state,
            WorkerAdminState::Disabled | WorkerAdminState::Revoked
        ) {
            return Err(WorkerDispatchError::WorkerNotActive {
                worker_id: worker_id.to_owned(),
                admin_state: worker.admin_state,
            });
        }

        let is_online = {
            let guard = self.state.read();
            let Some(slot) = guard.workers.get(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            match slot.connection_state {
                WorkerRuntimeConnectionState::Online => true,
                WorkerRuntimeConnectionState::Offline => {
                    return Err(WorkerDispatchError::WorkerOffline {
                        worker_id: worker_id.to_owned(),
                    });
                }
                WorkerRuntimeConnectionState::ReconnectingGrace => {
                    return Err(WorkerDispatchError::WorkerInReconnectGrace {
                        worker_id: worker_id.to_owned(),
                    });
                }
            }
        };
        let _ = is_online;

        let grace = grace_period.unwrap_or(self.config.credential_rotation_grace);
        let grace_ms = i64::try_from(grace.as_millis()).unwrap_or(i64::MAX).max(1);
        let grace_secs = u64::try_from((grace_ms.saturating_add(999)) / 1000)
            .unwrap_or(u64::MAX)
            .max(1);
        let now_ms = chrono::Utc::now().timestamp_millis();

        let issued = self
            .storage
            .workers()
            .rotate_worker_credential(worker_id, grace_ms, now_ms)
            .await
            .map_err(WorkerDispatchError::storage)?;

        let msg = PlatformToWorkerMessage::CredentialRotate(CredentialRotate {
            new_key_id: issued.record.key_id.clone(),
            new_credential: issued.credential.clone(),
            grace_period_secs: grace_secs,
        });
        self.send_to_online_worker(worker_id, &msg)
            .map_err(|_| WorkerDispatchError::NotificationAfterCommit)?;
        Ok(issued)
    }

    pub fn request_shutdown(&self) {
        let _guard = self.state.write();
        self.shutdown.cancel();
    }

    pub async fn broadcast_server_going_away(
        &self,
        reconnect_after_ms: u64,
        reason: Option<String>,
    ) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let frame_msg = PlatformToWorkerMessage::ServerGoingAway(ServerGoingAway {
            reconnect_after_ms,
            reason: reason.clone(),
        });
        let encoded = match encode_platform_message(&frame_msg) {
            Ok(encoded) => encoded,
            Err(error) => {
                tracing::warn!(error = ?error, "failed to encode server_going_away");
                return;
            }
        };

        struct ClosingWorker {
            worker_id: String,
            conn: Option<ActiveConnectionHandle>,
            lease: ConnectionLease,
            runtime_id: Option<RuntimeId>,
            drained: DrainedExecutionWaiters,
            admin_state: WorkerAdminState,
            avail: Vec<WorkerCapability>,
        }

        let closing: Vec<ClosingWorker> = {
            let mut guard = self.state.write();
            guard.closing = true;
            let mut list = Vec::new();
            for slot in guard.workers.values_mut() {
                let conn = slot.active_conn.take();
                let mut grace = slot.grace_state.take();
                if let Some(g) = &mut grace
                    && let Some(tx) = g.cancel_tx.take()
                {
                    let _ = tx.send(());
                }
                if conn.is_none() && grace.is_none() && slot.lease.epoch().is_none() {
                    continue;
                }
                let runtime_id = conn
                    .as_ref()
                    .map(|c| c.runtime_id.clone())
                    .or_else(|| grace.map(|g| g.runtime_id));
                slot.connection_state = WorkerRuntimeConnectionState::Offline;
                slot.disconnected_at_ms = Some(now_ms);
                slot.grace_expires_at_ms = None;
                slot.capability_slots.clear();
                slot.telemetry = None;
                let drained = slot.drain_all_execution_waiters();
                list.push(ClosingWorker {
                    worker_id: slot.worker_id.clone(),
                    conn,
                    lease: std::mem::take(&mut slot.lease),
                    runtime_id,
                    drained,
                    admin_state: slot.admin_state,
                    avail: slot.available_capabilities.clone(),
                });
            }
            list
        };

        let mut flush_waiters = Vec::new();
        let mut retained_conns = Vec::new();
        let close_reason =
            truncate_close_reason(reason.as_deref().unwrap_or("platform shutting down"));

        for item in closing {
            if let Some(conn) = item.conn {
                let (done_tx, done_rx) = oneshot::channel();
                let cmd = OutboundCommand::SendAndClose {
                    text: encoded.clone(),
                    close: ControlCloseFrame {
                        code: 1001,
                        reason: close_reason.clone(),
                    },
                    done: done_tx,
                };
                match conn.outbound_tx.try_send(cmd) {
                    Ok(()) => {
                        flush_waiters.push(done_rx);
                        retained_conns.push(conn);
                    }
                    Err(_) => {
                        let _ = conn
                            .close_signal_tx
                            .send(Some((1001, close_reason.clone())));
                    }
                }
            }
            let had_tasks = !item.drained.tasks.is_empty();
            let err = TaskError::new(
                TaskErrorCode::ExecutionFailed,
                "platform shutting down (server_going_away)",
            );
            item.drained.fail_all(&err, &err);

            let epoch = item.lease.epoch();
            item.lease.release().await;
            if item.runtime_id.is_some() {
                let registry = self.seams.extension_registry.read().clone();
                // 关闭时没有请求接收错误，注册表已逐个记录失败。
                drop(
                    registry
                        .on_worker_disconnected(&item.worker_id, item.runtime_id.as_ref(), epoch)
                        .await,
                );
            }
            self.emit_event(WorkerEvent::WorkerState {
                worker_id: item.worker_id.clone(),
                connection_state: WorkerRuntimeConnectionState::Offline,
                admin_state: Some(item.admin_state),
                runtime_id: item.runtime_id,
                timestamp_ms: now_ms,
            });
            self.emit_capacity_change(
                &item.worker_id,
                WorkerRuntimeConnectionState::Offline,
                Vec::new(),
                item.avail,
                now_ms,
            );
            if had_tasks {
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: item.worker_id,
                    active_task_ids: Vec::new(),
                    timestamp_ms: now_ms,
                });
            }
        }

        if !flush_waiters.is_empty() {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                futures::future::join_all(flush_waiters),
            )
            .await;
        }
        drop(retained_conns);
    }
}
