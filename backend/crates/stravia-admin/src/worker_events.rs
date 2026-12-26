use std::collections::HashMap;
use std::time::{Duration, Instant};
use stravia_worker::WorkerRuntimeView;

use futures::stream;
use stravia_worker::WorkerEvent;
use stravia_worker_contract::ModelDownloadStage;
use tokio::sync::broadcast;

use super::AdminService;

pub const TELEMETRY_THROTTLE_INTERVAL: Duration = Duration::from_secs(2);
pub const MODEL_DOWNLOAD_THROTTLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
struct DownloadThrottleEntry {
    at: Instant,
    downloaded_bytes: u64,
    total_bytes: u64,
    stage: ModelDownloadStage,
}

/// 节点实时事件流的限流状态机：对高频遥测与下载进度按时间/阶段/百分比节流，终态立即放行。
#[derive(Debug)]
pub struct WorkerEventThrottleState {
    telemetry_interval: Duration,
    download_interval: Duration,
    last_telemetry_emitted: HashMap<String, Instant>,
    last_download_emitted: HashMap<(String, String), DownloadThrottleEntry>,
}

impl Default for WorkerEventThrottleState {
    fn default() -> Self {
        Self::new(
            TELEMETRY_THROTTLE_INTERVAL,
            MODEL_DOWNLOAD_THROTTLE_INTERVAL,
        )
    }
}

impl WorkerEventThrottleState {
    pub fn new(telemetry_interval: Duration, download_interval: Duration) -> Self {
        Self {
            telemetry_interval,
            download_interval,
            last_telemetry_emitted: HashMap::new(),
            last_download_emitted: HashMap::new(),
        }
    }

    pub fn should_emit(&mut self, event: &WorkerEvent, now: Instant) -> bool {
        match event {
            WorkerEvent::WorkerState { .. }
            | WorkerEvent::ComponentJob { .. }
            | WorkerEvent::WorkerModelsChanged { .. }
            | WorkerEvent::WorkerTasksChanged { .. } => true,
            WorkerEvent::WorkerTelemetry { worker_id, .. } => {
                if let Some(last) = self.last_telemetry_emitted.get(worker_id)
                    && now.duration_since(*last) < self.telemetry_interval
                {
                    return false;
                }
                self.last_telemetry_emitted.insert(worker_id.clone(), now);
                true
            }
            WorkerEvent::ModelDownload {
                worker_id,
                job_id,
                progress,
                finished,
                ..
            } => {
                let key = (worker_id.clone(), job_id.as_str().to_owned());
                if finished.is_some() {
                    // 终态事件立即放行，并释放该下载任务的节流状态。
                    self.last_download_emitted.remove(&key);
                    return true;
                }
                let Some(prog) = progress else {
                    return true;
                };
                if let Some(prev) = self.last_download_emitted.get(&key) {
                    let stage_changed = prog.stage != prev.stage;
                    let interval_elapsed = now.duration_since(prev.at) >= self.download_interval;
                    let percent_delta_met = prog.total_bytes > 0
                        && (prog
                            .downloaded_bytes
                            .saturating_sub(prev.downloaded_bytes)
                            .saturating_mul(100)
                            >= prog.total_bytes
                            || (prog.downloaded_bytes >= prog.total_bytes
                                && prev.downloaded_bytes < prev.total_bytes));
                    if !stage_changed && !interval_elapsed && !percent_delta_met {
                        return false;
                    }
                }
                self.last_download_emitted.insert(
                    key,
                    DownloadThrottleEntry {
                        at: now,
                        downloaded_bytes: prog.downloaded_bytes,
                        total_bytes: prog.total_bytes,
                        stage: prog.stage,
                    },
                );
                true
            }
        }
    }
}

pub fn event_worker_id(event: &WorkerEvent) -> &str {
    match event {
        WorkerEvent::WorkerState { worker_id, .. }
        | WorkerEvent::WorkerTelemetry { worker_id, .. }
        | WorkerEvent::ComponentJob { worker_id, .. }
        | WorkerEvent::ModelDownload { worker_id, .. }
        | WorkerEvent::WorkerModelsChanged { worker_id, .. }
        | WorkerEvent::WorkerTasksChanged { worker_id, .. } => worker_id,
    }
}

impl AdminService {
    /// 订阅经 `worker_id` 过滤与节流后的节点实时事件流，在网关关闭或广播关闭时自动结束。
    pub fn subscribe_worker_events(
        &self,
        worker_id: Option<String>,
    ) -> impl futures::Stream<Item = WorkerEvent> + Send + 'static {
        let filter_worker_id = worker_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let rx = self.gw.worker_control_plane().subscribe_events();
        let shutdown = self.gw.shutdown_token();
        let throttle = WorkerEventThrottleState::default();

        stream::unfold(
            (rx, shutdown, filter_worker_id, throttle),
            |(mut rx, shutdown, filter_worker_id, mut throttle)| async move {
                loop {
                    if shutdown.is_cancelled() {
                        return None;
                    }
                    let recv = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return None,
                        recv = rx.recv() => recv,
                    };
                    match recv {
                        Ok(event) => {
                            if let Some(target_id) = &filter_worker_id
                                && event_worker_id(&event) != target_id.as_str()
                            {
                                continue;
                            }
                            if !throttle.should_emit(&event, Instant::now()) {
                                continue;
                            }
                            return Some((event, (rx, shutdown, filter_worker_id, throttle)));
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                skipped,
                                "worker events subscriber lagged; continuing stream"
                            );
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return None;
                        }
                    }
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::StreamExt;
    use stravia_core::Gateway;
    use stravia_core::config::GatewayConfig;
    use stravia_core::storage::MemoryStorage;
    use stravia_worker::WorkerEvent;
    use stravia_worker_contract::{
        JobId, ModelDownloadFinished, ModelDownloadOutcome, ModelDownloadProgress,
        ModelDownloadStage,
    };

    use super::*;
    use crate::GatewayAdminExt;
    use crate::workers::CreateWorkerRequest;

    #[test]
    fn throttle_rules_cover_telemetry_download_progress_and_terminal_reset() {
        let mut state = WorkerEventThrottleState::default();
        let t0 = Instant::now();

        let telem = WorkerEvent::WorkerTelemetry {
            worker_id: "w1".into(),
            telemetry: None,
            capability_slots: vec![],
            timestamp_ms: 1,
        };
        assert!(state.should_emit(&telem, t0));
        assert!(!state.should_emit(&telem, t0 + Duration::from_millis(1999)));
        assert!(state.should_emit(&telem, t0 + Duration::from_secs(2)));

        let dl = |bytes: u64, stage: ModelDownloadStage| WorkerEvent::ModelDownload {
            worker_id: "w1".into(),
            job_id: JobId::new("j1"),
            progress: Some(ModelDownloadProgress {
                job_id: JobId::new("j1"),
                stage,
                downloaded_bytes: bytes,
                total_bytes: 1000,
                bytes_per_sec: None,
                selected_mirror: None,
                completed_files: None,
                total_files: None,
                current_file: None,
            }),
            finished: None,
            timestamp_ms: 1,
        };

        assert!(state.should_emit(&dl(0, ModelDownloadStage::Downloading), t0));
        assert!(!state.should_emit(
            &dl(5, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(100),
        ));
        assert!(state.should_emit(
            &dl(10, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(150),
        ));
        assert!(state.should_emit(
            &dl(10, ModelDownloadStage::Verifying),
            t0 + Duration::from_millis(160),
        ));
        assert!(state.should_emit(
            &dl(10, ModelDownloadStage::Verifying),
            t0 + Duration::from_millis(700),
        ));

        let fin = WorkerEvent::ModelDownload {
            worker_id: "w1".into(),
            job_id: JobId::new("j1"),
            progress: None,
            finished: Some(ModelDownloadFinished {
                job_id: JobId::new("j1"),
                outcome: ModelDownloadOutcome::Cancelled,
            }),
            timestamp_ms: 2,
        };
        assert!(state.should_emit(&fin, t0 + Duration::from_millis(705)));
        assert!(state.should_emit(
            &dl(0, ModelDownloadStage::Downloading),
            t0 + Duration::from_millis(710),
        ));
    }

    #[tokio::test]
    async fn subscribe_worker_events_filters_and_closes_on_shutdown() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gw = Gateway::from_storage(
            GatewayConfig {
                data_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
        )
        .await?;

        let w1 = gw
            .admin()
            .create_worker(CreateWorkerRequest {
                name: "ev-w1".into(),
                notes: None,
                tags: None,
                node_policy: None,
            })
            .await?
            .worker
            .id;
        let w2 = gw
            .admin()
            .create_worker(CreateWorkerRequest {
                name: "ev-w2".into(),
                notes: None,
                tags: None,
                node_policy: None,
            })
            .await?
            .worker
            .id;

        let mut events = Box::pin(
            gw.admin()
                .subscribe_worker_events(Some(format!("  {w2}  "))),
        );
        let _ = gw.admin().disable_worker(&w1).await?;
        let _ = gw.admin().disable_worker(&w2).await?;

        let received = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await?
            .expect("expected filtered event");
        assert_eq!(event_worker_id(&received), w2);

        gw.request_shutdown();
        let closed = tokio::time::timeout(Duration::from_secs(2), events.next()).await?;
        assert!(closed.is_none());
        Ok(())
    }
}
