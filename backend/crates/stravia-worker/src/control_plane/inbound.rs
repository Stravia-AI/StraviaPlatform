use super::*;

impl WorkerControlPlane {
    pub(super) async fn handle_inbound_message(
        &self,
        worker_id: &str,
        runtime_id: &RuntimeId,
        msg: WorkerToPlatformMessage,
    ) -> Result<(), LoopExitReason> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        match msg {
            WorkerToPlatformMessage::Hello(_) => {
                return Err(LoopExitReason::ProtocolViolation {
                    code: 1002,
                    reason: "unexpected duplicate hello frame after handshake".to_owned(),
                });
            }
            WorkerToPlatformMessage::Heartbeat(hb) => {
                let (event, bucket_to_flush) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_heartbeat_seq.is_some_and(|prev| hb.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_heartbeat_seq = Some(hb.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    if let Some(telemetry) = hb.telemetry {
                        slot.telemetry = Some(telemetry);
                    }
                    let bucket_to_flush = if let Some(telemetry) = slot.telemetry.as_ref() {
                        let sample = WorkerTelemetrySample::from_heartbeat(
                            now_ms,
                            slot.hardware_snapshot.as_ref(),
                            telemetry,
                            &slot.capability_slots,
                            slot.in_flight_tasks.len(),
                        );
                        slot.record_telemetry_sample(sample)
                    } else {
                        None
                    };
                    (
                        WorkerEvent::WorkerTelemetry {
                            worker_id: worker_id.to_owned(),
                            telemetry: slot.telemetry.clone(),
                            capability_slots: slot.capability_slots.clone(),
                            timestamp_ms: now_ms,
                        },
                        bucket_to_flush,
                    )
                };
                if let Some(bucket) = bucket_to_flush {
                    self.persist_telemetry_bucket(bucket).await;
                }
                if let Err(error) = self
                    .storage
                    .workers()
                    .update_worker_snapshots(worker_id, None, None, Some(now_ms))
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist heartbeat last_seen_at");
                }
                self.emit_event(event);
            }
            WorkerToPlatformMessage::CapacityUpdate(cap) => {
                let (slots, avail, bucket_to_flush) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_capacity_seq.is_some_and(|prev| cap.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_capacity_seq = Some(cap.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    slot.capability_slots = cap.capability_slots;
                    slot.capacity_version = slot.capacity_version.wrapping_add(1);
                    let slots_total = slot
                        .capability_slots
                        .iter()
                        .map(|s| s.total_slots)
                        .fold(0u32, u32::saturating_add);
                    let slots_used = slot
                        .capability_slots
                        .iter()
                        .map(|s| s.used_slots)
                        .fold(0u32, u32::saturating_add);
                    let active_tasks = u32::try_from(slot.in_flight_tasks.len())
                        .unwrap_or(u32::MAX)
                        .max(slot.telemetry.as_ref().map_or(0, |t| t.active_tasks));
                    let bucket_to_flush =
                        slot.record_capacity_peak(now_ms, slots_total, slots_used, active_tasks);
                    (
                        slot.capability_slots.clone(),
                        slot.available_capabilities.clone(),
                        bucket_to_flush,
                    )
                };
                if let Some(bucket) = bucket_to_flush {
                    self.persist_telemetry_bucket(bucket).await;
                }
                self.emit_capacity_change(
                    worker_id,
                    WorkerRuntimeConnectionState::Online,
                    slots.clone(),
                    avail,
                    now_ms,
                );
                let telemetry = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.telemetry.clone());
                self.emit_event(WorkerEvent::WorkerTelemetry {
                    worker_id: worker_id.to_owned(),
                    telemetry,
                    capability_slots: slots,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::InventoryUpdate(inv) => {
                if has_duplicate_models(&inv.models) {
                    return Err(LoopExitReason::ProtocolViolation {
                        code: 1008,
                        reason: "inventory_update contains duplicate (engine_id, model_id)"
                            .to_owned(),
                    });
                }
                let (rt_snapshot, models, slots, avail) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    if slot.last_inventory_seq.is_some_and(|prev| inv.seq <= prev) {
                        return Ok(());
                    }
                    slot.last_inventory_seq = Some(inv.seq);
                    slot.last_seen_at_ms = Some(now_ms);
                    if let Some(rt) = slot.runtime_snapshot.as_mut() {
                        rt.installed_components = inv.installed_components;
                        rt.installed_engines = inv.installed_engines;
                    }
                    slot.models = inv.models;
                    slot.available_capabilities = inv.available_capabilities;
                    (
                        slot.runtime_snapshot.clone(),
                        slot.models.clone(),
                        slot.capability_slots.clone(),
                        slot.available_capabilities.clone(),
                    )
                };

                if let Err(error) = self
                    .storage
                    .workers()
                    .update_worker_snapshots(worker_id, None, rt_snapshot.as_ref(), Some(now_ms))
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to persist inventory runtime snapshot");
                }
                let reported = to_reported_models(&models, now_ms);
                if let Err(error) = self
                    .storage
                    .workers()
                    .sync_worker_models(worker_id, &reported, now_ms)
                    .await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "failed to sync worker models on inventory update");
                }
                self.emit_event(WorkerEvent::WorkerModelsChanged {
                    worker_id: worker_id.to_owned(),
                    models,
                    timestamp_ms: now_ms,
                });
                self.emit_capacity_change(
                    worker_id,
                    WorkerRuntimeConnectionState::Online,
                    slots,
                    avail,
                    now_ms,
                );
            }
            WorkerToPlatformMessage::CredentialRotated(rotated) => {
                match self
                    .storage
                    .workers()
                    .confirm_worker_credential_rotation(worker_id, &rotated.key_id)
                    .await
                {
                    Ok(true) => {
                        tracing::info!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            "worker confirmed dual-key credential rotation"
                        );
                    }
                    Ok(false) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            "credential rotation confirmation key_id did not match active key"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            key_id = %rotated.key_id,
                            error = ?error,
                            "failed to persist credential rotation confirmation"
                        );
                    }
                }
            }
            WorkerToPlatformMessage::OpenStreamAck(ack) => {
                self.complete_rpc(worker_id, ack.stream_id, Ok(()), |p| &mut p.stream_opens);
            }
            WorkerToPlatformMessage::OpenStreamRejected(rej) => {
                self.complete_rpc(worker_id, rej.stream_id, Err(rej.error), |p| {
                    &mut p.stream_opens
                });
            }
            WorkerToPlatformMessage::TaskProgress(progress) => {
                let tx = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.in_flight_tasks.get(&progress.task_id))
                    .map(|e| e.progress_tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send(progress);
                }
            }
            WorkerToPlatformMessage::TaskFinished(finished) => {
                let finished = *finished;
                let task_id = finished.task_id.clone();
                let (entry, active_task_ids) = {
                    let mut guard = self.state.write();
                    let Some(slot) = guard.workers.get_mut(worker_id) else {
                        return Ok(());
                    };
                    let entry = slot.in_flight_tasks.remove(&task_id);
                    slot.record_recently_finished(task_id.clone());
                    let mut active: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
                    active.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                    (entry, active)
                };
                if let Some(entry) = entry {
                    let _ = entry.finished_tx.send(finished.outcome);
                }
                let _ = self.send_to_online_worker(
                    worker_id,
                    &PlatformToWorkerMessage::TaskAck(TaskAck { task_id }),
                );
                self.emit_event(WorkerEvent::WorkerTasksChanged {
                    worker_id: worker_id.to_owned(),
                    active_task_ids,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ComponentPreflightResult(res) => {
                self.complete_rpc(worker_id, res.request_id.clone(), *res, |p| {
                    &mut p.component_preflights
                });
            }
            WorkerToPlatformMessage::ComponentProgress(progress) => {
                let tx = self
                    .state
                    .read()
                    .workers
                    .get(worker_id)
                    .and_then(|s| s.active_component_jobs.get(&progress.job_id))
                    .map(|e| e.progress_tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send(progress.clone());
                }
                self.emit_event(WorkerEvent::ComponentJob {
                    worker_id: worker_id.to_owned(),
                    job_id: progress.job_id.clone(),
                    component_id: progress.component_id.clone(),
                    progress: Some(progress),
                    finished: None,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ComponentFinished(finished) => {
                let finished = *finished;
                let entry = self
                    .state
                    .write()
                    .workers
                    .get_mut(worker_id)
                    .and_then(|s| s.active_component_jobs.remove(&finished.job_id));
                if let Some(entry) = entry {
                    let _ = entry.finished_tx.send(finished.outcome.clone());
                }
                self.emit_event(WorkerEvent::ComponentJob {
                    worker_id: worker_id.to_owned(),
                    job_id: finished.job_id,
                    component_id: finished.component_id,
                    progress: None,
                    finished: Some(finished.outcome),
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ExtEvent(event) => {
                let ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.to_owned(),
                    runtime_id: runtime_id.clone(),
                };
                let registry = self.seams.extension_registry.read().clone();
                if registry.get(&event.namespace).is_some() {
                    if let Err(error) = registry.handle_event(&ctx, event).await {
                        tracing::warn!(worker_id = %worker_id, error = ?error, "extension event handler error");
                    }
                } else {
                    tracing::warn!(
                        worker_id = %worker_id,
                        namespace = %event.namespace,
                        "received ext_event for unregistered namespace"
                    );
                }
            }
            WorkerToPlatformMessage::ExtResponse(response) => {
                let response = *response;
                let tx = self.state.write().workers.get_mut(worker_id).and_then(|s| {
                    s.pending_ext_requests
                        .remove(&(response.request_id.clone(), response.namespace.clone()))
                });
                let ctx = crate::seams::WorkerExtensionContext {
                    worker_id: worker_id.to_owned(),
                    runtime_id: runtime_id.clone(),
                };
                let registry = self.seams.extension_registry.read().clone();
                if registry.get(&response.namespace).is_some()
                    && let Err(error) = registry.handle_response(&ctx, response.clone()).await
                {
                    tracing::warn!(worker_id = %worker_id, error = ?error, "extension response handler error");
                }
                if let Some(tx) = tx {
                    let _ = tx.send(response);
                }
            }
            WorkerToPlatformMessage::HubResolveResponse(resp) => {
                self.complete_rpc(worker_id, resp.request_id.clone(), resp, |p| {
                    &mut p.hub_resolves
                });
            }
            WorkerToPlatformMessage::ModelDownloadProgress(progress) => {
                self.persist_download_progress(worker_id, &progress, now_ms)
                    .await;
                self.emit_event(WorkerEvent::ModelDownload {
                    worker_id: worker_id.to_owned(),
                    job_id: progress.job_id.clone(),
                    progress: Some(progress),
                    finished: None,
                    timestamp_ms: now_ms,
                });
            }
            WorkerToPlatformMessage::ModelDownloadFinished(finished) => {
                let finished = *finished;
                if let Some(slot) = self.state.write().workers.get_mut(worker_id) {
                    slot.active_download_jobs.remove(&finished.job_id);
                }
                self.persist_download_finished(worker_id, &finished, now_ms)
                    .await;
                self.emit_event(WorkerEvent::ModelDownload {
                    worker_id: worker_id.to_owned(),
                    job_id: finished.job_id.clone(),
                    progress: None,
                    finished: Some(finished.clone()),
                    timestamp_ms: now_ms,
                });
                let _ = self.send_to_online_worker(
                    worker_id,
                    &PlatformToWorkerMessage::ModelDownloadAck(ModelDownloadAck {
                        job_id: finished.job_id,
                    }),
                );
            }
            WorkerToPlatformMessage::ModelDeleteResponse(resp) => {
                self.complete_rpc(worker_id, resp.request_id.clone(), resp, |p| {
                    &mut p.model_deletes
                });
            }
            WorkerToPlatformMessage::ModelProbeLocalResponse(resp) => {
                self.complete_rpc(worker_id, resp.request_id.clone(), resp, |p| {
                    &mut p.model_probes
                });
            }
            WorkerToPlatformMessage::ModelImportLocalResponse(resp) => {
                self.complete_rpc(worker_id, resp.request_id.clone(), resp, |p| {
                    &mut p.model_imports
                });
            }
            WorkerToPlatformMessage::StorageGcResponse(resp) => {
                self.complete_rpc(worker_id, resp.request_id.clone(), resp, |p| {
                    &mut p.storage_gcs
                });
            }
        }
        Ok(())
    }
}
