use super::*;

impl WorkerControlPlane {
    pub async fn submit_task(
        &self,
        worker_id: &str,
        submit: TaskSubmit,
    ) -> Result<WorkerTaskHandle, WorkerDispatchError> {
        let task_id = submit.task_id.clone();
        let engine_id = submit.engine_id.clone();
        let is_text = matches!(
            submit.payload,
            TaskPayload::Embedding(_) | TaskPayload::Rerank(_)
        );
        let msg = PlatformToWorkerMessage::TaskSubmit(Box::new(submit));
        let encoded = encode_platform_message(&msg).map_err(|err| match err {
            stravia_worker_contract::ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            } => WorkerDispatchError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            },
            other => WorkerDispatchError::Internal(other.to_string()),
        })?;

        let (progress_tx, progress_rx) = mpsc::channel(TASK_PROGRESS_CHANNEL_CAPACITY);
        let (finished_tx, finished_rx) = oneshot::channel();

        let (runtime_id, active_task_ids) = {
            let mut guard = self.state.write();
            let Some(slot) = guard.workers.get_mut(worker_id) else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            if slot.is_draining() {
                return Err(WorkerDispatchError::WorkerDraining {
                    worker_id: worker_id.to_owned(),
                });
            }
            if slot.admin_state != WorkerAdminState::Active {
                return Err(WorkerDispatchError::WorkerNotActive {
                    worker_id: worker_id.to_owned(),
                    admin_state: slot.admin_state,
                });
            }
            match slot.connection_state {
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
                WorkerRuntimeConnectionState::Online => {}
            }
            let Some(conn) = slot.active_conn.as_ref() else {
                return Err(WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                });
            };
            // 选路后可能恰逢旧版节点重连；必须在与实际派发连接相同的锁内复核协商。
            if is_text {
                slot.require_text_retrieval(TaskErrorCode::ModelUnavailable)?;
            }
            if slot.in_flight_tasks.contains_key(&task_id) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate active task_id {}",
                    task_id
                )));
            }
            // 派发和登记在同一锁内完成，防止接管冻结后仍向旧队列写任务。
            slot.enqueue(encoded, false)?;
            slot.in_flight_tasks.insert(
                task_id.clone(),
                InFlightTaskEntry {
                    engine_id,
                    cancel_requested: false,
                    progress_tx,
                    finished_tx,
                },
            );
            let mut active: Vec<TaskId> = slot.in_flight_tasks.keys().cloned().collect();
            active.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            (conn.runtime_id.clone(), active)
        };
        self.emit_event(WorkerEvent::WorkerTasksChanged {
            worker_id: worker_id.to_owned(),
            active_task_ids,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        });
        Ok(WorkerTaskHandle {
            task_id,
            worker_id: worker_id.to_owned(),
            runtime_id,
            progress: progress_rx,
            finished: finished_rx,
        })
    }

    pub async fn cancel_task(
        &self,
        worker_id: &str,
        task_id: &TaskId,
        reason: TaskCancelReason,
    ) -> Result<(), WorkerDispatchError> {
        // 即使取消帧在断连期间无法送达，同一运行实例重连时也不能再保留任务。
        {
            let mut state = self.state.write();
            if let Some(slot) = state.workers.get_mut(worker_id)
                && let Some(entry) = slot.in_flight_tasks.get_mut(task_id)
            {
                entry.cancel_requested = true;
                if slot.connection_state == WorkerRuntimeConnectionState::ReconnectingGrace {
                    return Ok(());
                }
            }
        }
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::TaskCancel(TaskCancel {
                task_id: task_id.clone(),
                reason,
            }),
        )
    }

    pub async fn component_install(
        &self,
        worker_id: &str,
        install: ComponentInstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let job_id = install.job_id.clone();
        let component_id = install.component_id.clone();
        self.dispatch_component_job(
            worker_id,
            job_id,
            component_id,
            &PlatformToWorkerMessage::ComponentInstall(Box::new(install)),
        )
    }

    pub async fn component_uninstall(
        &self,
        worker_id: &str,
        uninstall: ComponentUninstall,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let job_id = uninstall.job_id.clone();
        let component_id = uninstall.component_id.clone();
        self.dispatch_component_job(
            worker_id,
            job_id,
            component_id,
            &PlatformToWorkerMessage::ComponentUninstall(uninstall),
        )
    }

    fn dispatch_component_job(
        &self,
        worker_id: &str,
        job_id: JobId,
        component_id: ComponentId,
        msg: &PlatformToWorkerMessage,
    ) -> Result<WorkerComponentJobHandle, WorkerDispatchError> {
        let encoded = encode_platform_message(msg).map_err(|err| match err {
            stravia_worker_contract::ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            } => WorkerDispatchError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            },
            other => WorkerDispatchError::Internal(other.to_string()),
        })?;
        let (progress_tx, progress_rx) = mpsc::channel(COMPONENT_PROGRESS_CHANNEL_CAPACITY);
        let (finished_tx, finished_rx) = oneshot::channel();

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
            slot.check_runtime_drain()?;
            if component_id.as_str() == stravia_worker_contract::COMPONENT_ID_ENGINE_LLAMA {
                slot.require_text_retrieval(TaskErrorCode::CapabilityDisabled)?;
            }
            if slot.active_component_jobs.contains_key(&job_id) {
                return Err(WorkerDispatchError::InvalidInput(format!(
                    "duplicate active component job_id {job_id}"
                )));
            }
            slot.enqueue(encoded, false)?;
            slot.active_component_jobs.insert(
                job_id.clone(),
                ActiveComponentJobEntry {
                    component_id: component_id.clone(),
                    progress_tx,
                    finished_tx,
                },
            );
        }
        Ok(WorkerComponentJobHandle {
            job_id,
            worker_id: worker_id.to_owned(),
            component_id,
            progress: progress_rx,
            finished: finished_rx,
        })
    }
}
