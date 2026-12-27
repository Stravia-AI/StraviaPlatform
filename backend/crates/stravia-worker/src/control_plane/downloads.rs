use super::*;

impl WorkerControlPlane {
    pub(super) async fn persist_download_progress(
        &self,
        worker_id: &str,
        progress: &ModelDownloadProgress,
        now_ms: i64,
    ) {
        let workers = self.storage.workers();
        if let Ok(Some(existing)) = workers.get_download_job(progress.job_id.as_str()).await {
            if existing.worker_id != worker_id {
                return;
            }
            if existing.status == WorkerDownloadJobStatus::Queued {
                let _ = workers
                    .transition_download_job(
                        progress.job_id.as_str(),
                        TransitionDownloadJob {
                            expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                            next_status: WorkerDownloadJobStatus::Running,
                            stage: None,
                            downloaded_bytes: None,
                            total_bytes: None,
                            selected_mirror: None,
                            increment_retry_count: false,
                            error_code: None,
                            error_message: None,
                        },
                        now_ms,
                    )
                    .await;
            }
        }
        let selected_mirror = progress
            .selected_mirror
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| Some(m.to_owned()));
        if let Err(error) = workers
            .update_download_job_progress(
                progress.job_id.as_str(),
                UpdateDownloadJobProgress {
                    stage: map_download_stage(progress.stage),
                    downloaded_bytes: progress.downloaded_bytes,
                    total_bytes: Some(progress.total_bytes),
                    selected_mirror,
                },
                now_ms,
            )
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %progress.job_id,
                error = ?error,
                "failed to persist model download progress"
            );
        }
    }

    pub(super) async fn persist_download_finished(
        &self,
        worker_id: &str,
        finished: &ModelDownloadFinished,
        now_ms: i64,
    ) {
        let workers = self.storage.workers();
        let Ok(Some(existing)) = workers.get_download_job(finished.job_id.as_str()).await else {
            return;
        };
        if existing.worker_id != worker_id || existing.status.is_terminal() {
            return;
        }
        if matches!(finished.outcome, ModelDownloadOutcome::Completed { .. })
            && existing.status == WorkerDownloadJobStatus::Queued
        {
            let _ = workers
                .transition_download_job(
                    finished.job_id.as_str(),
                    TransitionDownloadJob {
                        expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                        next_status: WorkerDownloadJobStatus::Running,
                        stage: None,
                        downloaded_bytes: None,
                        total_bytes: None,
                        selected_mirror: None,
                        increment_retry_count: false,
                        error_code: None,
                        error_message: None,
                    },
                    now_ms,
                )
                .await;
        }
        let transition = match &finished.outcome {
            ModelDownloadOutcome::Completed { model } => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Completed,
                stage: Some(Some(WorkerDownloadJobStage::Committing)),
                downloaded_bytes: Some(model.disk_bytes.max(existing.downloaded_bytes)),
                total_bytes: Some(model.disk_bytes.max(existing.total_bytes)),
                selected_mirror: None,
                increment_retry_count: false,
                error_code: Some(None),
                error_message: Some(None),
            },
            ModelDownloadOutcome::Failed { error, .. } => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Failed,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: true,
                error_code: Some(Some(error.code.as_str().to_owned())),
                error_message: Some(Some(error.message.clone())),
            },
            ModelDownloadOutcome::Cancelled => TransitionDownloadJob {
                expected_statuses: vec![
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ],
                next_status: WorkerDownloadJobStatus::Cancelled,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: Some(None),
                error_message: Some(None),
            },
        };
        if let Err(error) = workers
            .transition_download_job(finished.job_id.as_str(), transition, now_ms)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %finished.job_id,
                error = ?error,
                "failed to persist model download terminal transition"
            );
        }
    }

    pub async fn start_model_download(
        &self,
        worker_id: &str,
        start: ModelDownloadStart,
    ) -> Result<(), WorkerDispatchError> {
        let job_id = start.job_id.clone();
        let text = start.engine_id.as_str() == stravia_worker_contract::ENGINE_ID_LLAMA_CPP;
        let encoded = encode_dispatch(&PlatformToWorkerMessage::ModelDownloadStart(Box::new(
            start,
        )))?;
        let mut state = self.state.write();
        let slot =
            state
                .workers
                .get_mut(worker_id)
                .ok_or_else(|| WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                })?;
        slot.check_runtime_drain()?;
        slot.enqueue(encoded, text)?;
        slot.active_download_jobs.insert(job_id);
        Ok(())
    }

    pub async fn pause_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelDownloadPause(ModelDownloadPause {
                job_id: job_id.clone(),
            }),
        )
    }

    pub async fn resume_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
    ) -> Result<(), WorkerDispatchError> {
        let job = self
            .storage
            .workers()
            .get_download_job(job_id.as_str())
            .await
            .map_err(|err| WorkerDispatchError::Internal(err.to_string()))?
            .filter(|job| job.worker_id == worker_id)
            .ok_or_else(|| WorkerDispatchError::InvalidInput("unknown download job".to_owned()))?;
        let frame = encode_dispatch(&PlatformToWorkerMessage::ModelDownloadResume(
            stravia_worker_contract::ModelDownloadResume {
                job_id: job_id.clone(),
            },
        ))?;
        let state = self.state.read();
        let slot =
            state
                .workers
                .get(worker_id)
                .ok_or_else(|| WorkerDispatchError::WorkerOffline {
                    worker_id: worker_id.to_owned(),
                })?;
        slot.check_runtime_drain()?;
        slot.enqueue(
            frame,
            job.engine_id == stravia_worker_contract::ENGINE_ID_LLAMA_CPP,
        )
    }

    pub async fn cancel_model_download(
        &self,
        worker_id: &str,
        job_id: &JobId,
        cleanup_staging: bool,
    ) -> Result<(), WorkerDispatchError> {
        self.send_to_online_worker(
            worker_id,
            &PlatformToWorkerMessage::ModelDownloadCancel(
                stravia_worker_contract::ModelDownloadCancel {
                    job_id: job_id.clone(),
                    cleanup_staging,
                },
            ),
        )
    }
}

fn map_download_stage(stage: ModelDownloadStage) -> Option<WorkerDownloadJobStage> {
    match stage {
        ModelDownloadStage::Preflight => Some(WorkerDownloadJobStage::Preflight),
        ModelDownloadStage::ProbingMirrors => Some(WorkerDownloadJobStage::ProbingMirrors),
        ModelDownloadStage::Downloading => Some(WorkerDownloadJobStage::Downloading),
        ModelDownloadStage::Verifying => Some(WorkerDownloadJobStage::Verifying),
        ModelDownloadStage::Committing => Some(WorkerDownloadJobStage::Committing),
        ModelDownloadStage::Unknown => None,
    }
}

pub(super) fn reconcile_downloads(
    reported: &[ActiveDownloadJobSnapshot],
    db_jobs: &[WorkerModelDownloadJobRecord],
    text_enabled: bool,
    reconcile: &mut ReconcileDirectives,
    post_hello_messages: &mut Vec<PlatformToWorkerMessage>,
) {
    if reported.is_empty() {
        return;
    }
    let db_by_id: HashMap<&str, &WorkerModelDownloadJobRecord> =
        db_jobs.iter().map(|j| (j.id.as_str(), j)).collect();
    for item in reported {
        let is_unacked_terminal = matches!(
            item.state,
            DownloadJobState::CompletedUnacked | DownloadJobState::FailedUnacked
        );
        match db_by_id.get(item.job_id.as_str()) {
            Some(db_job) => match db_job.status {
                WorkerDownloadJobStatus::Completed
                | WorkerDownloadJobStatus::Failed
                | WorkerDownloadJobStatus::Cancelled => {
                    if is_unacked_terminal {
                        post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadAck(
                            ModelDownloadAck {
                                job_id: item.job_id.clone(),
                            },
                        ));
                    } else {
                        reconcile.cancel_download_job_ids.push(item.job_id.clone());
                    }
                }
                WorkerDownloadJobStatus::Queued | WorkerDownloadJobStatus::Running
                    if db_job.engine_id != stravia_worker_contract::ENGINE_ID_LLAMA_CPP
                        || text_enabled =>
                {
                    if is_unacked_terminal {
                        reconcile
                            .resend_completed_download_job_ids
                            .push(item.job_id.clone());
                    } else {
                        reconcile.resume_download_job_ids.push(item.job_id.clone());
                    }
                }
                WorkerDownloadJobStatus::Paused
                | WorkerDownloadJobStatus::Queued
                | WorkerDownloadJobStatus::Running => {
                    if is_unacked_terminal {
                        reconcile
                            .resend_completed_download_job_ids
                            .push(item.job_id.clone());
                    } else if item.state == DownloadJobState::Running {
                        post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadPause(
                            ModelDownloadPause {
                                job_id: item.job_id.clone(),
                            },
                        ));
                    }
                }
            },
            None => {
                if is_unacked_terminal {
                    post_hello_messages.push(PlatformToWorkerMessage::ModelDownloadAck(
                        ModelDownloadAck {
                            job_id: item.job_id.clone(),
                        },
                    ));
                } else {
                    reconcile.cancel_download_job_ids.push(item.job_id.clone());
                }
            }
        }
    }
}
