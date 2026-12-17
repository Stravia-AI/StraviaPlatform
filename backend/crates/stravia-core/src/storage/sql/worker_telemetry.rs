use anyhow::Context;

use stravia_worker::WorkerTelemetryBucketRecord;

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct WorkerTelemetryBucketRow {
    worker_id: String,
    bucket_start_ms: i64,
    sample_count: i64,
    vram_total_bytes: Option<i64>,
    vram_used_bytes_sum: Option<i64>,
    vram_used_bytes_max: Option<i64>,
    vram_sample_count: i64,
    gpu_utilization_percent_sum: Option<f64>,
    gpu_utilization_percent_max: Option<f64>,
    gpu_utilization_sample_count: i64,
    gpu_temperature_celsius_sum: Option<f64>,
    gpu_temperature_celsius_max: Option<f64>,
    gpu_temperature_sample_count: i64,
    ram_total_bytes: Option<i64>,
    ram_used_bytes_sum: Option<i64>,
    ram_used_bytes_max: Option<i64>,
    ram_sample_count: i64,
    cpu_utilization_percent_sum: Option<f64>,
    cpu_utilization_percent_max: Option<f64>,
    cpu_utilization_sample_count: i64,
    disk_total_bytes: Option<i64>,
    disk_available_bytes_min: Option<i64>,
    slots_total_max: i64,
    slots_used_sum: i64,
    slots_used_max: i64,
    active_tasks_sum: i64,
    active_tasks_max: i64,
    queued_tasks_sum: i64,
    queued_tasks_max: i64,
    active_downloads_max: i64,
    updated_at: i64,
}

impl WorkerTelemetryBucketRow {
    pub(in crate::storage) fn try_into_record(self) -> anyhow::Result<WorkerTelemetryBucketRecord> {
        Ok(WorkerTelemetryBucketRecord {
            worker_id: self.worker_id,
            bucket_start_ms: self.bucket_start_ms,
            sample_count: u64::try_from(self.sample_count).context("negative sample_count")?,
            vram_total_bytes: self
                .vram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative vram_total_bytes")?,
            vram_used_bytes_sum: self
                .vram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative vram_used_bytes_sum")?,
            vram_used_bytes_max: self
                .vram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative vram_used_bytes_max")?,
            vram_sample_count: u64::try_from(self.vram_sample_count)
                .context("negative vram_sample_count")?,
            gpu_utilization_percent_sum: self.gpu_utilization_percent_sum,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max,
            gpu_utilization_sample_count: u64::try_from(self.gpu_utilization_sample_count)
                .context("negative gpu_utilization_sample_count")?,
            gpu_temperature_celsius_sum: self.gpu_temperature_celsius_sum,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max,
            gpu_temperature_sample_count: u64::try_from(self.gpu_temperature_sample_count)
                .context("negative gpu_temperature_sample_count")?,
            ram_total_bytes: self
                .ram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative ram_total_bytes")?,
            ram_used_bytes_sum: self
                .ram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative ram_used_bytes_sum")?,
            ram_used_bytes_max: self
                .ram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative ram_used_bytes_max")?,
            ram_sample_count: u64::try_from(self.ram_sample_count)
                .context("negative ram_sample_count")?,
            cpu_utilization_percent_sum: self.cpu_utilization_percent_sum,
            cpu_utilization_percent_max: self.cpu_utilization_percent_max,
            cpu_utilization_sample_count: u64::try_from(self.cpu_utilization_sample_count)
                .context("negative cpu_utilization_sample_count")?,
            disk_total_bytes: self
                .disk_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative disk_total_bytes")?,
            disk_available_bytes_min: self
                .disk_available_bytes_min
                .map(u64::try_from)
                .transpose()
                .context("negative disk_available_bytes_min")?,
            slots_total_max: u32::try_from(self.slots_total_max)
                .context("invalid slots_total_max")?,
            slots_used_sum: u64::try_from(self.slots_used_sum)
                .context("negative slots_used_sum")?,
            slots_used_max: u32::try_from(self.slots_used_max).context("invalid slots_used_max")?,
            active_tasks_sum: u64::try_from(self.active_tasks_sum)
                .context("negative active_tasks_sum")?,
            active_tasks_max: u32::try_from(self.active_tasks_max)
                .context("invalid active_tasks_max")?,
            queued_tasks_sum: u64::try_from(self.queued_tasks_sum)
                .context("negative queued_tasks_sum")?,
            queued_tasks_max: u32::try_from(self.queued_tasks_max)
                .context("invalid queued_tasks_max")?,
            active_downloads_max: u32::try_from(self.active_downloads_max)
                .context("invalid active_downloads_max")?,
            updated_at: self.updated_at,
            gpu_devices: Vec::new(),
        })
    }
}

#[derive(sqlx::FromRow)]
pub(in crate::storage) struct WorkerTelemetryGpuBucketRow {
    pub(in crate::storage) bucket_start_ms: i64,
    device_id: String,
    vram_total_bytes: Option<i64>,
    vram_used_bytes_sum: Option<i64>,
    vram_used_bytes_max: Option<i64>,
    vram_sample_count: i64,
    gpu_utilization_percent_sum: Option<f64>,
    gpu_utilization_percent_max: Option<f64>,
    gpu_utilization_sample_count: i64,
    gpu_temperature_celsius_sum: Option<f64>,
    gpu_temperature_celsius_max: Option<f64>,
    gpu_temperature_sample_count: i64,
}

impl WorkerTelemetryGpuBucketRow {
    pub(in crate::storage) fn try_into_record(
        self,
    ) -> anyhow::Result<stravia_worker::WorkerTelemetryGpuBucketRecord> {
        Ok(stravia_worker::WorkerTelemetryGpuBucketRecord {
            device_id: self.device_id,
            vram_total_bytes: self
                .vram_total_bytes
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_total_bytes")?,
            vram_used_bytes_sum: self
                .vram_used_bytes_sum
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_used_bytes_sum")?,
            vram_used_bytes_max: self
                .vram_used_bytes_max
                .map(u64::try_from)
                .transpose()
                .context("negative gpu vram_used_bytes_max")?,
            vram_sample_count: u64::try_from(self.vram_sample_count)
                .context("negative gpu vram_sample_count")?,
            gpu_utilization_percent_sum: self.gpu_utilization_percent_sum,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max,
            gpu_utilization_sample_count: u64::try_from(self.gpu_utilization_sample_count)
                .context("negative gpu utilization_sample_count")?,
            gpu_temperature_celsius_sum: self.gpu_temperature_celsius_sum,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max,
            gpu_temperature_sample_count: u64::try_from(self.gpu_temperature_sample_count)
                .context("negative gpu temperature_sample_count")?,
        })
    }
}
