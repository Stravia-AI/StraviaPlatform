use super::*;

impl WorkerSlotState {
    pub(super) fn record_telemetry_sample(
        &mut self,
        sample: WorkerTelemetrySample,
    ) -> Option<WorkerTelemetryBucketRecord> {
        let cutoff_ms = sample.timestamp_ms.saturating_sub(TELEMETRY_RING_WINDOW_MS);
        while self
            .telemetry_ring
            .front()
            .is_some_and(|front| front.timestamp_ms < cutoff_ms)
        {
            self.telemetry_ring.pop_front();
        }
        while self.telemetry_ring.len() >= TELEMETRY_RING_MAX_SAMPLES {
            self.telemetry_ring.pop_front();
        }
        let bucket_start_ms = floor_bucket_start_ms(sample.timestamp_ms, TELEMETRY_BUCKET_MS);
        let to_flush = match self.pending_telemetry_bucket.as_mut() {
            Some(pending) if pending.bucket_start_ms == bucket_start_ms => {
                pending.record_sample(&sample);
                None
            }
            Some(_) => {
                self.pending_telemetry_bucket
                    .replace(WorkerTelemetryBucketRecord::from_sample(
                        self.worker_id.clone(),
                        &sample,
                    ))
            }
            None => {
                self.pending_telemetry_bucket = Some(WorkerTelemetryBucketRecord::from_sample(
                    self.worker_id.clone(),
                    &sample,
                ));
                None
            }
        };
        self.telemetry_ring.push_back(sample);
        to_flush
    }

    pub(super) fn record_capacity_peak(
        &mut self,
        timestamp_ms: i64,
        slots_total: u32,
        slots_used: u32,
        active_tasks: u32,
    ) -> Option<WorkerTelemetryBucketRecord> {
        if let Some(latest) = self.telemetry_ring.back_mut()
            && timestamp_ms.saturating_sub(latest.timestamp_ms) <= 15_000
        {
            latest.raise_concurrency_peak(slots_total, slots_used, active_tasks);
        }
        let bucket_start_ms = floor_bucket_start_ms(timestamp_ms, TELEMETRY_BUCKET_MS);
        match self.pending_telemetry_bucket.as_mut() {
            Some(pending) if pending.bucket_start_ms == bucket_start_ms => {
                pending.record_capacity_peak(timestamp_ms, slots_total, slots_used, active_tasks);
                None
            }
            Some(_) => self.pending_telemetry_bucket.replace(
                WorkerTelemetryBucketRecord::from_capacity_update(
                    self.worker_id.clone(),
                    timestamp_ms,
                    slots_total,
                    slots_used,
                    active_tasks,
                ),
            ),
            None => {
                self.pending_telemetry_bucket =
                    Some(WorkerTelemetryBucketRecord::from_capacity_update(
                        self.worker_id.clone(),
                        timestamp_ms,
                        slots_total,
                        slots_used,
                        active_tasks,
                    ));
                None
            }
        }
    }
}

impl WorkerControlPlane {
    pub(super) async fn persist_telemetry_bucket(&self, bucket: WorkerTelemetryBucketRecord) {
        if let Err(error) = self
            .storage
            .workers()
            .upsert_worker_telemetry_bucket(&bucket)
            .await
        {
            tracing::warn!(
                worker_id = %bucket.worker_id,
                bucket_start_ms = bucket.bucket_start_ms,
                error = ?error,
                "failed to persist worker telemetry bucket"
            );
            // 若仍是同一分钟且节点仍在内存槽位中，将未落盘增量并回 pending，减少瞬时写锁错误造成的数据丢失。
            let mut guard = self.state.write();
            if let Some(slot) = guard.workers.get_mut(&bucket.worker_id) {
                match slot.pending_telemetry_bucket.as_mut() {
                    Some(existing) if existing.bucket_start_ms == bucket.bucket_start_ms => {
                        existing.merge_from(&bucket);
                    }
                    None => {
                        slot.pending_telemetry_bucket = Some(bucket);
                    }
                    Some(_) => {}
                }
            }
        }
    }

    pub fn worker_telemetry_memory_state(&self, worker_id: &str) -> WorkerTelemetryMemoryState {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let cutoff_ms = now_ms.saturating_sub(TELEMETRY_RING_WINDOW_MS);
        let guard = self.state.read();
        let Some(slot) = guard.workers.get(worker_id) else {
            return WorkerTelemetryMemoryState::default();
        };
        let ring_samples = slot
            .telemetry_ring
            .iter()
            .filter(|sample| sample.timestamp_ms >= cutoff_ms)
            .cloned()
            .collect();
        WorkerTelemetryMemoryState {
            ring_samples,
            pending_bucket: slot.pending_telemetry_bucket.clone(),
        }
    }

    pub async fn flush_stale_telemetry(&self, now_ms: i64) {
        let current_bucket_ms = floor_bucket_start_ms(now_ms, TELEMETRY_BUCKET_MS);
        let stale: Vec<WorkerTelemetryBucketRecord> = {
            let mut guard = self.state.write();
            guard
                .workers
                .values_mut()
                .filter_map(|slot| {
                    if slot
                        .pending_telemetry_bucket
                        .as_ref()
                        .is_some_and(|pending| pending.bucket_start_ms < current_bucket_ms)
                    {
                        slot.pending_telemetry_bucket.take()
                    } else {
                        None
                    }
                })
                .collect()
        };
        for bucket in stale {
            self.persist_telemetry_bucket(bucket).await;
        }
    }

    pub async fn flush_pending_telemetry(&self) {
        let pending: Vec<WorkerTelemetryBucketRecord> = {
            let mut guard = self.state.write();
            guard
                .workers
                .values_mut()
                .filter_map(|slot| slot.pending_telemetry_bucket.take())
                .collect()
        };
        for bucket in pending {
            self.persist_telemetry_bucket(bucket).await;
        }
    }
}
