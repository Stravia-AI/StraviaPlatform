//! Worker 历史硬件遥测：内存 15s 近实时环形缓冲样本、1 分钟 DB 聚合桶、
//! 多窗口（1h / 6h / 24h / 7d）时间序列拼接与下采样规则。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use stravia_worker_contract::{CapabilitySlot, HardwareSnapshot, TelemetrySnapshot};

use crate::worker::types::normalize_non_empty;

/// 持久化聚合桶固定粒度：1 分钟（60,000 ms）。
pub const TELEMETRY_BUCKET_MS: i64 = 60_000;
/// 内存近实时环形缓冲覆盖时长：1 小时。
pub const TELEMETRY_RING_WINDOW_MS: i64 = 3_600_000;
/// 单节点内存环形缓冲硬上限（15s 心跳约 240 点/小时，留出重连余量）。
pub const TELEMETRY_RING_MAX_SAMPLES: usize = 360;
/// 数据库聚合桶保留天数。
pub const TELEMETRY_RETENTION_DAYS: u32 = 7;
/// 数据库聚合桶保留毫秒数（7 天）。
pub const TELEMETRY_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 保留期清理额外宽限（1 小时），避免 7d 查询边界桶在扫描瞬间被提前删除。
pub const TELEMETRY_RETENTION_SWEEP_GRACE_MS: i64 = 3_600_000;

/// 将毫秒时间戳向下对齐到 `step_ms` 边界（欧几里得下取整）。
#[inline]
pub fn floor_bucket_start_ms(timestamp_ms: i64, step_ms: i64) -> i64 {
    debug_assert!(step_ms > 0);
    timestamp_ms.div_euclid(step_ms) * step_ms
}

/// 历史硬件遥测查询窗口。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerTelemetryHistoryWindow {
    #[default]
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "6h")]
    SixHours,
    #[serde(rename = "24h")]
    TwentyFourHours,
    #[serde(rename = "7d")]
    SevenDays,
}

impl WorkerTelemetryHistoryWindow {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "" | "1h" => Ok(Self::OneHour),
            "6h" => Ok(Self::SixHours),
            "24h" => Ok(Self::TwentyFourHours),
            "7d" => Ok(Self::SevenDays),
            other => Err(format!(
                "invalid telemetry history window `{other}`; expected one of: 1h, 6h, 24h, 7d"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneHour => "1h",
            Self::SixHours => "6h",
            Self::TwentyFourHours => "24h",
            Self::SevenDays => "7d",
        }
    }

    pub const fn span_ms(self) -> i64 {
        match self {
            Self::OneHour => 3_600_000,
            Self::SixHours => 6 * 3_600_000,
            Self::TwentyFourHours => 24 * 3_600_000,
            Self::SevenDays => 7 * 24 * 3_600_000,
        }
    }

    /// 响应主步长：1h 为 15s 近实时步长，其余为下采样聚合桶步长。
    pub const fn step_ms(self) -> i64 {
        match self {
            Self::OneHour => 15_000,
            Self::SixHours => 5 * 60_000,
            Self::TwentyFourHours => 15 * 60_000,
            Self::SevenDays => 60 * 60_000,
        }
    }

    pub const fn rollup_resolution(self) -> WorkerTelemetryPointResolution {
        match self {
            Self::OneHour => WorkerTelemetryPointResolution::Bucket1m,
            Self::SixHours => WorkerTelemetryPointResolution::Rollup5m,
            Self::TwentyFourHours => WorkerTelemetryPointResolution::Rollup15m,
            Self::SevenDays => WorkerTelemetryPointResolution::Rollup1h,
        }
    }
}

/// 单个时间点的来源与粒度标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerTelemetryPointResolution {
    #[serde(rename = "15s")]
    Raw15s,
    #[serde(rename = "1m")]
    Bucket1m,
    #[serde(rename = "5m")]
    Rollup5m,
    #[serde(rename = "15m")]
    Rollup15m,
    #[serde(rename = "1h")]
    Rollup1h,
}

/// 单张 GPU 在单次 15s 遥测样本中的瞬时读数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerGpuTelemetrySample {
    pub device_id: String,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub gpu_utilization_percent: Option<f64>,
    pub gpu_temperature_celsius: Option<f64>,
}

/// 内存中保存的单次 15s 遥测样本。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerTelemetrySample {
    pub timestamp_ms: i64,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub gpu_utilization_percent: Option<f64>,
    pub gpu_temperature_celsius: Option<f64>,
    pub ram_total_bytes: Option<u64>,
    pub ram_used_bytes: Option<u64>,
    /// 预留字段：待 `stravia-worker` 上报 CPU 利用率后填充（0.0..=100.0）。
    pub cpu_utilization_percent: Option<f64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
    pub slots_total: u32,
    pub slots_used: u32,
    pub active_tasks: u32,
    pub queued_tasks: u32,
    pub active_downloads: u32,
    pub gpu_devices: Vec<WorkerGpuTelemetrySample>,
}

impl WorkerTelemetrySample {
    pub fn from_heartbeat(
        timestamp_ms: i64,
        hardware: Option<&HardwareSnapshot>,
        telemetry: &TelemetrySnapshot,
        capability_slots: &[CapabilitySlot],
        active_task_count: usize,
    ) -> Self {
        let vram_total_bytes = hardware
            .filter(|h| !h.gpu_devices.is_empty())
            .map(|h| {
                h.gpu_devices
                    .iter()
                    .map(|g| g.total_vram_bytes)
                    .fold(0u64, u64::saturating_add)
            })
            .or_else(|| {
                (!telemetry.gpu_devices.is_empty()).then(|| {
                    telemetry
                        .gpu_devices
                        .iter()
                        .map(|g| g.used_vram_bytes.saturating_add(g.free_vram_bytes))
                        .fold(0u64, u64::saturating_add)
                })
            });

        let vram_used_bytes = if !telemetry.gpu_devices.is_empty() {
            Some(
                telemetry
                    .gpu_devices
                    .iter()
                    .map(|g| g.used_vram_bytes)
                    .fold(0u64, u64::saturating_add),
            )
        } else {
            hardware.filter(|h| !h.gpu_devices.is_empty()).map(|h| {
                h.gpu_devices
                    .iter()
                    .map(|g| g.total_vram_bytes.saturating_sub(g.free_vram_bytes))
                    .fold(0u64, u64::saturating_add)
            })
        };

        let gpu_utilization_percent = telemetry
            .gpu_devices
            .iter()
            .filter_map(|g| g.utilization_percent)
            .max()
            .map(|u| f64::from(u.min(100)));

        let gpu_temperature_celsius = telemetry
            .gpu_devices
            .iter()
            .filter_map(|g| g.temperature_celsius)
            .max()
            .map(f64::from);

        let gpu_devices: Vec<WorkerGpuTelemetrySample> = if !telemetry.gpu_devices.is_empty() {
            telemetry
                .gpu_devices
                .iter()
                .filter_map(|dev| {
                    let device_id = dev.device_id.trim();
                    if device_id.is_empty() {
                        return None;
                    }
                    let hw_total = hardware
                        .and_then(|h| {
                            h.gpu_devices
                                .iter()
                                .find(|g| g.device_id.trim() == device_id)
                        })
                        .map(|g| g.total_vram_bytes)
                        .filter(|&v| v > 0);
                    let total = hw_total.or_else(|| {
                        let sum = dev.used_vram_bytes.saturating_add(dev.free_vram_bytes);
                        (sum > 0).then_some(sum)
                    });
                    Some(WorkerGpuTelemetrySample {
                        device_id: device_id.to_owned(),
                        vram_total_bytes: total,
                        vram_used_bytes: Some(dev.used_vram_bytes),
                        gpu_utilization_percent: dev
                            .utilization_percent
                            .map(|u| f64::from(u.min(100))),
                        gpu_temperature_celsius: dev.temperature_celsius.map(f64::from),
                    })
                })
                .collect()
        } else if let Some(hw) = hardware.filter(|h| !h.gpu_devices.is_empty()) {
            hw.gpu_devices
                .iter()
                .filter_map(|dev| {
                    let device_id = dev.device_id.trim();
                    if device_id.is_empty() {
                        return None;
                    }
                    Some(WorkerGpuTelemetrySample {
                        device_id: device_id.to_owned(),
                        vram_total_bytes: (dev.total_vram_bytes > 0)
                            .then_some(dev.total_vram_bytes),
                        vram_used_bytes: Some(
                            dev.total_vram_bytes.saturating_sub(dev.free_vram_bytes),
                        ),
                        gpu_utilization_percent: None,
                        gpu_temperature_celsius: None,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let ram_total_bytes = hardware
            .map(|h| h.total_memory_bytes)
            .filter(|&bytes| bytes > 0);
        let ram_used_bytes = ram_total_bytes.and_then(|total| {
            let avail = telemetry
                .available_memory_bytes
                .or_else(|| hardware.map(|h| h.available_memory_bytes))?;
            Some(total.saturating_sub(avail))
        });

        let disk_total_bytes = hardware
            .map(|h| h.storage.runtime_root_total_bytes)
            .filter(|&bytes| bytes > 0);
        let disk_available_bytes = telemetry
            .runtime_root_available_bytes
            .or_else(|| hardware.map(|h| h.storage.runtime_root_available_bytes));

        let slots_total = capability_slots
            .iter()
            .map(|s| s.total_slots)
            .fold(0u32, u32::saturating_add);
        let slots_used = capability_slots
            .iter()
            .map(|s| s.used_slots)
            .fold(0u32, u32::saturating_add);
        let active_tasks = telemetry
            .active_tasks
            .max(u32::try_from(active_task_count).unwrap_or(u32::MAX));

        Self {
            timestamp_ms,
            vram_total_bytes,
            vram_used_bytes,
            gpu_utilization_percent,
            gpu_temperature_celsius,
            ram_total_bytes,
            ram_used_bytes,
            cpu_utilization_percent: None,
            disk_total_bytes,
            disk_available_bytes,
            slots_total,
            slots_used,
            active_tasks,
            queued_tasks: telemetry.queued_tasks,
            active_downloads: telemetry.active_downloads,
            gpu_devices,
        }
    }

    pub fn from_hello(
        timestamp_ms: i64,
        hardware: &HardwareSnapshot,
        capability_slots: &[CapabilitySlot],
        active_task_count: usize,
    ) -> Self {
        let vram_total_bytes = (!hardware.gpu_devices.is_empty()).then(|| {
            hardware
                .gpu_devices
                .iter()
                .map(|g| g.total_vram_bytes)
                .fold(0u64, u64::saturating_add)
        });
        let vram_used_bytes = (!hardware.gpu_devices.is_empty()).then(|| {
            hardware
                .gpu_devices
                .iter()
                .map(|g| g.total_vram_bytes.saturating_sub(g.free_vram_bytes))
                .fold(0u64, u64::saturating_add)
        });
        let gpu_devices: Vec<WorkerGpuTelemetrySample> = hardware
            .gpu_devices
            .iter()
            .filter_map(|dev| {
                let device_id = dev.device_id.trim();
                if device_id.is_empty() {
                    return None;
                }
                Some(WorkerGpuTelemetrySample {
                    device_id: device_id.to_owned(),
                    vram_total_bytes: (dev.total_vram_bytes > 0).then_some(dev.total_vram_bytes),
                    vram_used_bytes: Some(dev.total_vram_bytes.saturating_sub(dev.free_vram_bytes)),
                    gpu_utilization_percent: None,
                    gpu_temperature_celsius: None,
                })
            })
            .collect();
        let ram_total_bytes =
            (hardware.total_memory_bytes > 0).then_some(hardware.total_memory_bytes);
        let ram_used_bytes =
            ram_total_bytes.map(|total| total.saturating_sub(hardware.available_memory_bytes));
        let disk_total_bytes = (hardware.storage.runtime_root_total_bytes > 0)
            .then_some(hardware.storage.runtime_root_total_bytes);
        let disk_available_bytes = Some(hardware.storage.runtime_root_available_bytes);
        let slots_total = capability_slots
            .iter()
            .map(|s| s.total_slots)
            .fold(0u32, u32::saturating_add);
        let slots_used = capability_slots
            .iter()
            .map(|s| s.used_slots)
            .fold(0u32, u32::saturating_add);
        let active_tasks = u32::try_from(active_task_count).unwrap_or(u32::MAX);

        Self {
            timestamp_ms,
            vram_total_bytes,
            vram_used_bytes,
            gpu_utilization_percent: None,
            gpu_temperature_celsius: None,
            ram_total_bytes,
            ram_used_bytes,
            cpu_utilization_percent: None,
            disk_total_bytes,
            disk_available_bytes,
            slots_total,
            slots_used,
            active_tasks,
            queued_tasks: 0,
            active_downloads: 0,
            gpu_devices,
        }
    }

    /// 在不干扰硬件采样的前提下，抬升当前 15s 样本记录到的并发峰值（捕获短于 15s 的突发任务）。
    pub fn raise_concurrency_peak(&mut self, slots_total: u32, slots_used: u32, active_tasks: u32) {
        self.slots_total = self.slots_total.max(slots_total);
        self.slots_used = self.slots_used.max(slots_used);
        self.active_tasks = self.active_tasks.max(active_tasks);
    }

    pub fn to_history_point(&self) -> WorkerTelemetryHistoryPoint {
        WorkerTelemetryHistoryPoint {
            timestamp_ms: self.timestamp_ms,
            resolution: WorkerTelemetryPointResolution::Raw15s,
            sample_count: 1,
            vram_total_bytes: self.vram_total_bytes,
            vram_used_bytes_avg: self.vram_used_bytes,
            vram_used_bytes_max: self.vram_used_bytes,
            gpu_utilization_percent_avg: self.gpu_utilization_percent,
            gpu_utilization_percent_max: self.gpu_utilization_percent,
            gpu_temperature_celsius_avg: self.gpu_temperature_celsius,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius,
            ram_total_bytes: self.ram_total_bytes,
            ram_used_bytes_avg: self.ram_used_bytes,
            ram_used_bytes_max: self.ram_used_bytes,
            cpu_utilization_percent_avg: self.cpu_utilization_percent,
            cpu_utilization_percent_max: self.cpu_utilization_percent,
            disk_total_bytes: self.disk_total_bytes,
            disk_available_bytes_min: self.disk_available_bytes,
            slots_total_max: self.slots_total,
            slots_used_avg: f64::from(self.slots_used),
            slots_used_max: self.slots_used,
            active_tasks_avg: f64::from(self.active_tasks),
            active_tasks_max: self.active_tasks,
            queued_tasks_avg: f64::from(self.queued_tasks),
            queued_tasks_max: self.queued_tasks,
            active_downloads_max: self.active_downloads,
            gpu_devices: self
                .gpu_devices
                .iter()
                .map(|dev| WorkerGpuTelemetryHistoryPoint {
                    device_id: dev.device_id.clone(),
                    vram_total_bytes: dev.vram_total_bytes,
                    vram_used_bytes_avg: dev.vram_used_bytes,
                    vram_used_bytes_max: dev.vram_used_bytes,
                    gpu_utilization_percent_avg: dev.gpu_utilization_percent,
                    gpu_utilization_percent_max: dev.gpu_utilization_percent,
                    gpu_temperature_celsius_avg: dev.gpu_temperature_celsius,
                    gpu_temperature_celsius_max: dev.gpu_temperature_celsius,
                })
                .collect(),
        }
    }
}

/// 单张 GPU 的 1 分钟持久聚合桶记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerTelemetryGpuBucketRecord {
    pub device_id: String,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_sum: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,
    pub vram_sample_count: u64,

    pub gpu_utilization_percent_sum: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,
    pub gpu_utilization_sample_count: u64,

    pub gpu_temperature_celsius_sum: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,
    pub gpu_temperature_sample_count: u64,
}

impl WorkerTelemetryGpuBucketRecord {
    pub fn from_sample(sample: &WorkerGpuTelemetrySample) -> Self {
        let gpu_util = sample
            .gpu_utilization_percent
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        let gpu_temp = sample.gpu_temperature_celsius.filter(|v| v.is_finite());
        Self {
            device_id: sample.device_id.clone(),
            vram_total_bytes: sample.vram_total_bytes,
            vram_used_bytes_sum: sample.vram_used_bytes,
            vram_used_bytes_max: sample.vram_used_bytes,
            vram_sample_count: u64::from(sample.vram_used_bytes.is_some()),
            gpu_utilization_percent_sum: gpu_util,
            gpu_utilization_percent_max: gpu_util,
            gpu_utilization_sample_count: u64::from(gpu_util.is_some()),
            gpu_temperature_celsius_sum: gpu_temp,
            gpu_temperature_celsius_max: gpu_temp,
            gpu_temperature_sample_count: u64::from(gpu_temp.is_some()),
        }
    }

    pub fn merge_from(&mut self, other: &Self) {
        if other.vram_total_bytes.is_some() {
            self.vram_total_bytes = other.vram_total_bytes;
        }
        merge_u64_agg(
            &mut self.vram_used_bytes_sum,
            &mut self.vram_used_bytes_max,
            &mut self.vram_sample_count,
            other.vram_used_bytes_sum,
            other.vram_used_bytes_max,
            other.vram_sample_count,
        );
        merge_f64_agg(
            &mut self.gpu_utilization_percent_sum,
            &mut self.gpu_utilization_percent_max,
            &mut self.gpu_utilization_sample_count,
            other.gpu_utilization_percent_sum,
            other.gpu_utilization_percent_max,
            other.gpu_utilization_sample_count,
        );
        merge_f64_agg(
            &mut self.gpu_temperature_celsius_sum,
            &mut self.gpu_temperature_celsius_max,
            &mut self.gpu_temperature_sample_count,
            other.gpu_temperature_celsius_sum,
            other.gpu_temperature_celsius_max,
            other.gpu_temperature_sample_count,
        );
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let _ = normalize_non_empty(&self.device_id, "gpu_device.device_id")?;
        validate_u64_agg(
            "gpu_device.vram",
            self.vram_used_bytes_sum,
            self.vram_used_bytes_max,
            self.vram_sample_count,
        )?;
        validate_percent_agg(
            "gpu_device.gpu_utilization",
            self.gpu_utilization_percent_sum,
            self.gpu_utilization_percent_max,
            self.gpu_utilization_sample_count,
        )?;
        validate_f64_agg(
            "gpu_device.gpu_temperature",
            self.gpu_temperature_celsius_sum,
            self.gpu_temperature_celsius_max,
            self.gpu_temperature_sample_count,
        )?;
        Ok(())
    }

    pub fn to_history_point(&self) -> WorkerGpuTelemetryHistoryPoint {
        let vram_used_bytes_avg = match (self.vram_used_bytes_sum, self.vram_sample_count) {
            (Some(sum), cnt) if cnt > 0 => Some((sum as f64 / cnt as f64).round() as u64),
            _ => None,
        };
        let gpu_utilization_percent_avg = match (
            self.gpu_utilization_percent_sum,
            self.gpu_utilization_sample_count,
        ) {
            (Some(sum), cnt) if cnt > 0 => Some(round_1dp(sum / cnt as f64)),
            _ => None,
        };
        let gpu_temperature_celsius_avg = match (
            self.gpu_temperature_celsius_sum,
            self.gpu_temperature_sample_count,
        ) {
            (Some(sum), cnt) if cnt > 0 => Some(round_1dp(sum / cnt as f64)),
            _ => None,
        };
        WorkerGpuTelemetryHistoryPoint {
            device_id: self.device_id.clone(),
            vram_total_bytes: self.vram_total_bytes,
            vram_used_bytes_avg,
            vram_used_bytes_max: self.vram_used_bytes_max,
            gpu_utilization_percent_avg,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max.map(round_1dp),
            gpu_temperature_celsius_avg,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max.map(round_1dp),
        }
    }
}

/// 1 分钟持久聚合桶记录（兼作写入输入与合并/下采样中间态）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerTelemetryBucketRecord {
    pub worker_id: String,
    pub bucket_start_ms: i64,
    pub sample_count: u64,

    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_sum: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,
    pub vram_sample_count: u64,

    pub gpu_utilization_percent_sum: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,
    pub gpu_utilization_sample_count: u64,

    pub gpu_temperature_celsius_sum: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,
    pub gpu_temperature_sample_count: u64,

    pub ram_total_bytes: Option<u64>,
    pub ram_used_bytes_sum: Option<u64>,
    pub ram_used_bytes_max: Option<u64>,
    pub ram_sample_count: u64,

    pub cpu_utilization_percent_sum: Option<f64>,
    pub cpu_utilization_percent_max: Option<f64>,
    pub cpu_utilization_sample_count: u64,

    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes_min: Option<u64>,

    pub slots_total_max: u32,
    pub slots_used_sum: u64,
    pub slots_used_max: u32,
    pub active_tasks_sum: u64,
    pub active_tasks_max: u32,
    pub queued_tasks_sum: u64,
    pub queued_tasks_max: u32,
    pub active_downloads_max: u32,

    pub updated_at: i64,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<WorkerTelemetryGpuBucketRecord>,
}

impl WorkerTelemetryBucketRecord {
    pub fn from_sample(worker_id: String, sample: &WorkerTelemetrySample) -> Self {
        let bucket_start_ms = floor_bucket_start_ms(sample.timestamp_ms, TELEMETRY_BUCKET_MS);
        let cpu_util = sample
            .cpu_utilization_percent
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        let gpu_util = sample
            .gpu_utilization_percent
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        let gpu_temp = sample.gpu_temperature_celsius.filter(|v| v.is_finite());

        Self {
            worker_id,
            bucket_start_ms,
            sample_count: 1,
            vram_total_bytes: sample.vram_total_bytes,
            vram_used_bytes_sum: sample.vram_used_bytes,
            vram_used_bytes_max: sample.vram_used_bytes,
            vram_sample_count: u64::from(sample.vram_used_bytes.is_some()),
            gpu_utilization_percent_sum: gpu_util,
            gpu_utilization_percent_max: gpu_util,
            gpu_utilization_sample_count: u64::from(gpu_util.is_some()),
            gpu_temperature_celsius_sum: gpu_temp,
            gpu_temperature_celsius_max: gpu_temp,
            gpu_temperature_sample_count: u64::from(gpu_temp.is_some()),
            ram_total_bytes: sample.ram_total_bytes,
            ram_used_bytes_sum: sample.ram_used_bytes,
            ram_used_bytes_max: sample.ram_used_bytes,
            ram_sample_count: u64::from(sample.ram_used_bytes.is_some()),
            cpu_utilization_percent_sum: cpu_util,
            cpu_utilization_percent_max: cpu_util,
            cpu_utilization_sample_count: u64::from(cpu_util.is_some()),
            disk_total_bytes: sample.disk_total_bytes,
            disk_available_bytes_min: sample.disk_available_bytes,
            slots_total_max: sample.slots_total,
            slots_used_sum: u64::from(sample.slots_used),
            slots_used_max: sample.slots_used,
            active_tasks_sum: u64::from(sample.active_tasks),
            active_tasks_max: sample.active_tasks,
            queued_tasks_sum: u64::from(sample.queued_tasks),
            queued_tasks_max: sample.queued_tasks,
            active_downloads_max: sample.active_downloads,
            updated_at: sample.timestamp_ms,
            gpu_devices: sample
                .gpu_devices
                .iter()
                .map(WorkerTelemetryGpuBucketRecord::from_sample)
                .collect(),
        }
    }

    pub fn from_capacity_update(
        worker_id: String,
        timestamp_ms: i64,
        slots_total: u32,
        slots_used: u32,
        active_tasks: u32,
    ) -> Self {
        Self {
            worker_id,
            bucket_start_ms: floor_bucket_start_ms(timestamp_ms, TELEMETRY_BUCKET_MS),
            sample_count: 1,
            vram_total_bytes: None,
            vram_used_bytes_sum: None,
            vram_used_bytes_max: None,
            vram_sample_count: 0,
            gpu_utilization_percent_sum: None,
            gpu_utilization_percent_max: None,
            gpu_utilization_sample_count: 0,
            gpu_temperature_celsius_sum: None,
            gpu_temperature_celsius_max: None,
            gpu_temperature_sample_count: 0,
            ram_total_bytes: None,
            ram_used_bytes_sum: None,
            ram_used_bytes_max: None,
            ram_sample_count: 0,
            cpu_utilization_percent_sum: None,
            cpu_utilization_percent_max: None,
            cpu_utilization_sample_count: 0,
            disk_total_bytes: None,
            disk_available_bytes_min: None,
            slots_total_max: slots_total,
            slots_used_sum: u64::from(slots_used),
            slots_used_max: slots_used,
            active_tasks_sum: u64::from(active_tasks),
            active_tasks_max: active_tasks,
            queued_tasks_sum: 0,
            queued_tasks_max: 0,
            active_downloads_max: 0,
            updated_at: timestamp_ms,
            gpu_devices: Vec::new(),
        }
    }

    pub fn record_sample(&mut self, sample: &WorkerTelemetrySample) {
        let single = Self::from_sample(self.worker_id.clone(), sample);
        self.merge_from(&single);
    }

    /// 仅更新并发峰值，不改变硬件采样分母或均值。
    pub fn record_capacity_peak(
        &mut self,
        timestamp_ms: i64,
        slots_total: u32,
        slots_used: u32,
        active_tasks: u32,
    ) {
        self.slots_total_max = self.slots_total_max.max(slots_total);
        self.slots_used_max = self.slots_used_max.max(slots_used);
        self.active_tasks_max = self.active_tasks_max.max(active_tasks);
        self.updated_at = self.updated_at.max(timestamp_ms);
    }

    /// 将同一分钟或同一滚卷桶的另一份聚合增量精确合并到当前桶。
    pub fn merge_from(&mut self, other: &Self) {
        self.sample_count = self.sample_count.saturating_add(other.sample_count);

        if other.vram_total_bytes.is_some() {
            self.vram_total_bytes = other.vram_total_bytes;
        }
        merge_u64_agg(
            &mut self.vram_used_bytes_sum,
            &mut self.vram_used_bytes_max,
            &mut self.vram_sample_count,
            other.vram_used_bytes_sum,
            other.vram_used_bytes_max,
            other.vram_sample_count,
        );

        merge_f64_agg(
            &mut self.gpu_utilization_percent_sum,
            &mut self.gpu_utilization_percent_max,
            &mut self.gpu_utilization_sample_count,
            other.gpu_utilization_percent_sum,
            other.gpu_utilization_percent_max,
            other.gpu_utilization_sample_count,
        );

        merge_f64_agg(
            &mut self.gpu_temperature_celsius_sum,
            &mut self.gpu_temperature_celsius_max,
            &mut self.gpu_temperature_sample_count,
            other.gpu_temperature_celsius_sum,
            other.gpu_temperature_celsius_max,
            other.gpu_temperature_sample_count,
        );

        if other.ram_total_bytes.is_some() {
            self.ram_total_bytes = other.ram_total_bytes;
        }
        merge_u64_agg(
            &mut self.ram_used_bytes_sum,
            &mut self.ram_used_bytes_max,
            &mut self.ram_sample_count,
            other.ram_used_bytes_sum,
            other.ram_used_bytes_max,
            other.ram_sample_count,
        );

        merge_f64_agg(
            &mut self.cpu_utilization_percent_sum,
            &mut self.cpu_utilization_percent_max,
            &mut self.cpu_utilization_sample_count,
            other.cpu_utilization_percent_sum,
            other.cpu_utilization_percent_max,
            other.cpu_utilization_sample_count,
        );

        if other.disk_total_bytes.is_some() {
            self.disk_total_bytes = other.disk_total_bytes;
        }
        self.disk_available_bytes_min = match (
            self.disk_available_bytes_min,
            other.disk_available_bytes_min,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        self.slots_total_max = self.slots_total_max.max(other.slots_total_max);
        self.slots_used_sum = self.slots_used_sum.saturating_add(other.slots_used_sum);
        self.slots_used_max = self.slots_used_max.max(other.slots_used_max);
        self.active_tasks_sum = self.active_tasks_sum.saturating_add(other.active_tasks_sum);
        self.active_tasks_max = self.active_tasks_max.max(other.active_tasks_max);
        self.queued_tasks_sum = self.queued_tasks_sum.saturating_add(other.queued_tasks_sum);
        self.queued_tasks_max = self.queued_tasks_max.max(other.queued_tasks_max);
        self.active_downloads_max = self.active_downloads_max.max(other.active_downloads_max);
        self.updated_at = self.updated_at.max(other.updated_at);

        for other_gpu in &other.gpu_devices {
            if let Some(existing) = self
                .gpu_devices
                .iter_mut()
                .find(|g| g.device_id == other_gpu.device_id)
            {
                existing.merge_from(other_gpu);
            } else {
                self.gpu_devices.push(other_gpu.clone());
            }
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let _ = normalize_non_empty(&self.worker_id, "worker_id")?;
        anyhow::ensure!(
            self.bucket_start_ms >= 0 && self.bucket_start_ms % TELEMETRY_BUCKET_MS == 0,
            "bucket_start_ms must be non-negative and aligned to {TELEMETRY_BUCKET_MS}ms"
        );
        anyhow::ensure!(self.sample_count > 0, "sample_count must be positive");

        validate_u64_agg(
            "vram",
            self.vram_used_bytes_sum,
            self.vram_used_bytes_max,
            self.vram_sample_count,
        )?;
        validate_percent_agg(
            "gpu_utilization",
            self.gpu_utilization_percent_sum,
            self.gpu_utilization_percent_max,
            self.gpu_utilization_sample_count,
        )?;
        validate_f64_agg(
            "gpu_temperature",
            self.gpu_temperature_celsius_sum,
            self.gpu_temperature_celsius_max,
            self.gpu_temperature_sample_count,
        )?;
        validate_u64_agg(
            "ram",
            self.ram_used_bytes_sum,
            self.ram_used_bytes_max,
            self.ram_sample_count,
        )?;
        validate_percent_agg(
            "cpu_utilization",
            self.cpu_utilization_percent_sum,
            self.cpu_utilization_percent_max,
            self.cpu_utilization_sample_count,
        )?;
        for gpu in &self.gpu_devices {
            gpu.validate()?;
        }
        Ok(())
    }

    pub fn to_history_point(
        &self,
        timestamp_ms: i64,
        resolution: WorkerTelemetryPointResolution,
    ) -> WorkerTelemetryHistoryPoint {
        let sample_denom = self.sample_count.max(1) as f64;
        let vram_used_bytes_avg = match (self.vram_used_bytes_sum, self.vram_sample_count) {
            (Some(sum), cnt) if cnt > 0 => Some((sum as f64 / cnt as f64).round() as u64),
            _ => None,
        };
        let gpu_utilization_percent_avg = match (
            self.gpu_utilization_percent_sum,
            self.gpu_utilization_sample_count,
        ) {
            (Some(sum), cnt) if cnt > 0 => Some(round_1dp(sum / cnt as f64)),
            _ => None,
        };
        let gpu_temperature_celsius_avg = match (
            self.gpu_temperature_celsius_sum,
            self.gpu_temperature_sample_count,
        ) {
            (Some(sum), cnt) if cnt > 0 => Some(round_1dp(sum / cnt as f64)),
            _ => None,
        };
        let ram_used_bytes_avg = match (self.ram_used_bytes_sum, self.ram_sample_count) {
            (Some(sum), cnt) if cnt > 0 => Some((sum as f64 / cnt as f64).round() as u64),
            _ => None,
        };
        let cpu_utilization_percent_avg = match (
            self.cpu_utilization_percent_sum,
            self.cpu_utilization_sample_count,
        ) {
            (Some(sum), cnt) if cnt > 0 => Some(round_1dp(sum / cnt as f64)),
            _ => None,
        };

        WorkerTelemetryHistoryPoint {
            timestamp_ms,
            resolution,
            sample_count: self.sample_count,
            vram_total_bytes: self.vram_total_bytes,
            vram_used_bytes_avg,
            vram_used_bytes_max: self.vram_used_bytes_max,
            gpu_utilization_percent_avg,
            gpu_utilization_percent_max: self.gpu_utilization_percent_max.map(round_1dp),
            gpu_temperature_celsius_avg,
            gpu_temperature_celsius_max: self.gpu_temperature_celsius_max.map(round_1dp),
            ram_total_bytes: self.ram_total_bytes,
            ram_used_bytes_avg,
            ram_used_bytes_max: self.ram_used_bytes_max,
            cpu_utilization_percent_avg,
            cpu_utilization_percent_max: self.cpu_utilization_percent_max.map(round_1dp),
            disk_total_bytes: self.disk_total_bytes,
            disk_available_bytes_min: self.disk_available_bytes_min,
            slots_total_max: self.slots_total_max,
            slots_used_avg: round_2dp(self.slots_used_sum as f64 / sample_denom),
            slots_used_max: self.slots_used_max,
            active_tasks_avg: round_2dp(self.active_tasks_sum as f64 / sample_denom),
            active_tasks_max: self.active_tasks_max,
            queued_tasks_avg: round_2dp(self.queued_tasks_sum as f64 / sample_denom),
            queued_tasks_max: self.queued_tasks_max,
            active_downloads_max: self.active_downloads_max,
            gpu_devices: self
                .gpu_devices
                .iter()
                .map(WorkerTelemetryGpuBucketRecord::to_history_point)
                .collect(),
        }
    }
}

/// 内存态快照（供管理 API 一次性读取环形缓冲与当前未刷盘 1 分钟增量）。
#[derive(Debug, Clone, Default)]
pub struct WorkerTelemetryMemoryState {
    pub ring_samples: Vec<WorkerTelemetrySample>,
    pub pending_bucket: Option<WorkerTelemetryBucketRecord>,
}

/// 单张 GPU 在单个历史时间点上的聚合读数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerGpuTelemetryHistoryPoint {
    pub device_id: String,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_avg: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,
    pub gpu_utilization_percent_avg: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,
    pub gpu_temperature_celsius_avg: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,
}

/// 历史视图中用于渲染多卡切换图例的 GPU 设备元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTelemetryGpuDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub backend: String,
    pub vram_total_bytes: u64,
}

/// `GET /api/v1/workers/{id}/telemetry/history` 返回的单个时间点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerTelemetryHistoryPoint {
    pub timestamp_ms: i64,
    pub resolution: WorkerTelemetryPointResolution,
    pub sample_count: u64,

    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes_avg: Option<u64>,
    pub vram_used_bytes_max: Option<u64>,

    pub gpu_utilization_percent_avg: Option<f64>,
    pub gpu_utilization_percent_max: Option<f64>,

    pub gpu_temperature_celsius_avg: Option<f64>,
    pub gpu_temperature_celsius_max: Option<f64>,

    pub ram_total_bytes: Option<u64>,
    pub ram_used_bytes_avg: Option<u64>,
    pub ram_used_bytes_max: Option<u64>,

    /// 预留可空字段：待 `stravia-worker` 上报后自动有值。
    pub cpu_utilization_percent_avg: Option<f64>,
    pub cpu_utilization_percent_max: Option<f64>,

    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes_min: Option<u64>,

    pub slots_total_max: u32,
    pub slots_used_avg: f64,
    pub slots_used_max: u32,
    pub active_tasks_avg: f64,
    pub active_tasks_max: u32,
    pub queued_tasks_avg: f64,
    pub queued_tasks_max: u32,
    pub active_downloads_max: u32,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<WorkerGpuTelemetryHistoryPoint>,
}

/// `GET /api/v1/workers/{id}/telemetry/history` 完整视图。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerTelemetryHistoryView {
    pub worker_id: String,
    pub window: WorkerTelemetryHistoryWindow,
    pub start_ms: i64,
    pub end_ms: i64,
    pub step_ms: i64,
    pub retention_days: u32,
    pub has_gpu: bool,
    pub gpu_count: usize,
    pub has_cpu_utilization: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_gpu_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<WorkerTelemetryGpuDeviceInfo>,
    pub vram_total_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub points: Vec<WorkerTelemetryHistoryPoint>,
}

/// 合并 DB 1 分钟桶 + 内存态（15s 环与未刷盘增量）并按窗口输出时间序列点。
pub fn build_telemetry_history_points(
    window: WorkerTelemetryHistoryWindow,
    start_ms: i64,
    end_ms: i64,
    db_buckets: &[WorkerTelemetryBucketRecord],
    memory: &WorkerTelemetryMemoryState,
) -> Vec<WorkerTelemetryHistoryPoint> {
    match window {
        WorkerTelemetryHistoryWindow::OneHour => {
            let mut ring_in_window: Vec<&WorkerTelemetrySample> = memory
                .ring_samples
                .iter()
                .filter(|s| s.timestamp_ms >= start_ms && s.timestamp_ms <= end_ms)
                .collect();
            ring_in_window.sort_by_key(|s| s.timestamp_ms);

            // 若内存环覆盖了最近一段（如重启后 20 分钟），仅取严格早于内存首点所在分钟的 DB 1 分钟桶补齐前半段，
            // 避免同一分钟既出 1m 桶又出 15s 原始点导致时间倒退或重复。
            let db_cutoff_exclusive = ring_in_window
                .first()
                .map(|first| floor_bucket_start_ms(first.timestamp_ms, TELEMETRY_BUCKET_MS));

            let mut points = Vec::with_capacity(db_buckets.len() + ring_in_window.len());
            for bucket in db_buckets {
                if bucket.bucket_start_ms < floor_bucket_start_ms(start_ms, TELEMETRY_BUCKET_MS)
                    || bucket.bucket_start_ms > end_ms
                {
                    continue;
                }
                if let Some(cutoff) = db_cutoff_exclusive
                    && bucket.bucket_start_ms >= cutoff
                {
                    continue;
                }
                points.push(bucket.to_history_point(
                    bucket.bucket_start_ms,
                    WorkerTelemetryPointResolution::Bucket1m,
                ));
            }
            for sample in ring_in_window {
                points.push(sample.to_history_point());
            }
            points
        }
        WorkerTelemetryHistoryWindow::SixHours
        | WorkerTelemetryHistoryWindow::TwentyFourHours
        | WorkerTelemetryHistoryWindow::SevenDays => {
            let step_ms = window.step_ms();
            let resolution = window.rollup_resolution();
            let aligned_start = floor_bucket_start_ms(start_ms, step_ms);

            // 先按 1 分钟键合并 DB 桶与未刷盘内存增量（pending_bucket 严格为未刷盘增量，绝不重复计数）。
            let mut merged_1m: BTreeMap<i64, WorkerTelemetryBucketRecord> = BTreeMap::new();
            for bucket in db_buckets {
                if bucket.bucket_start_ms < aligned_start || bucket.bucket_start_ms > end_ms {
                    continue;
                }
                merged_1m
                    .entry(bucket.bucket_start_ms)
                    .and_modify(|existing| existing.merge_from(bucket))
                    .or_insert_with(|| bucket.clone());
            }
            if let Some(pending) = &memory.pending_bucket
                && pending.bucket_start_ms >= aligned_start
                && pending.bucket_start_ms <= end_ms
            {
                merged_1m
                    .entry(pending.bucket_start_ms)
                    .and_modify(|existing| existing.merge_from(pending))
                    .or_insert_with(|| pending.clone());
            }

            // 再按窗口步长（5m / 15m / 1h）精确滚卷。
            let mut rolled: BTreeMap<i64, WorkerTelemetryBucketRecord> = BTreeMap::new();
            for bucket in merged_1m.into_values() {
                let rollup_start = floor_bucket_start_ms(bucket.bucket_start_ms, step_ms);
                rolled
                    .entry(rollup_start)
                    .and_modify(|acc| acc.merge_from(&bucket))
                    .or_insert_with(|| {
                        let mut initial = bucket;
                        initial.bucket_start_ms = rollup_start;
                        initial
                    });
            }

            rolled
                .into_iter()
                .map(|(ts, bucket)| bucket.to_history_point(ts, resolution))
                .collect()
        }
    }
}

fn merge_u64_agg(
    dst_sum: &mut Option<u64>,
    dst_max: &mut Option<u64>,
    dst_cnt: &mut u64,
    src_sum: Option<u64>,
    src_max: Option<u64>,
    src_cnt: u64,
) {
    if src_cnt == 0 {
        return;
    }
    if let (Some(s), Some(m)) = (src_sum, src_max) {
        *dst_sum = Some(dst_sum.unwrap_or(0).saturating_add(s));
        *dst_max = Some(dst_max.map_or(m, |cur| cur.max(m)));
        *dst_cnt = dst_cnt.saturating_add(src_cnt);
    }
}

fn merge_f64_agg(
    dst_sum: &mut Option<f64>,
    dst_max: &mut Option<f64>,
    dst_cnt: &mut u64,
    src_sum: Option<f64>,
    src_max: Option<f64>,
    src_cnt: u64,
) {
    if src_cnt == 0 {
        return;
    }
    if let (Some(s), Some(m)) = (src_sum, src_max)
        && s.is_finite()
        && m.is_finite()
    {
        *dst_sum = Some(dst_sum.unwrap_or(0.0) + s);
        *dst_max = Some(dst_max.map_or(m, |cur| cur.max(m)));
        *dst_cnt = dst_cnt.saturating_add(src_cnt);
    }
}

fn validate_u64_agg(
    name: &str,
    sum: Option<u64>,
    max: Option<u64>,
    count: u64,
) -> anyhow::Result<()> {
    if count == 0 {
        anyhow::ensure!(
            sum.is_none() && max.is_none(),
            "{name} sum/max must be None when sample_count is 0"
        );
    } else {
        anyhow::ensure!(
            sum.is_some() && max.is_some(),
            "{name} sum/max must be Some when sample_count > 0"
        );
    }
    Ok(())
}

fn validate_f64_agg(
    name: &str,
    sum: Option<f64>,
    max: Option<f64>,
    count: u64,
) -> anyhow::Result<()> {
    if count == 0 {
        anyhow::ensure!(
            sum.is_none() && max.is_none(),
            "{name} sum/max must be None when sample_count is 0"
        );
    } else {
        let s = sum.ok_or_else(|| anyhow::anyhow!("{name} sum missing"))?;
        let m = max.ok_or_else(|| anyhow::anyhow!("{name} max missing"))?;
        anyhow::ensure!(s.is_finite() && m.is_finite(), "{name} must be finite");
    }
    Ok(())
}

fn validate_percent_agg(
    name: &str,
    sum: Option<f64>,
    max: Option<f64>,
    count: u64,
) -> anyhow::Result<()> {
    validate_f64_agg(name, sum, max, count)?;
    if let (Some(s), Some(m)) = (sum, max) {
        anyhow::ensure!(s >= 0.0, "{name} sum must be >= 0");
        anyhow::ensure!((0.0..=100.0).contains(&m), "{name} max must be in 0..=100");
    }
    Ok(())
}

fn round_1dp(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round_2dp(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(
        ts: i64,
        vram_gb: u64,
        util: Option<f64>,
        ram_gb: u64,
        slots: u32,
    ) -> WorkerTelemetrySample {
        let gib = 1024 * 1024 * 1024;
        WorkerTelemetrySample {
            timestamp_ms: ts,
            vram_total_bytes: Some(24 * gib),
            vram_used_bytes: Some(vram_gb * gib),
            gpu_utilization_percent: util,
            gpu_temperature_celsius: util.map(|u| 40.0 + u * 0.4),
            ram_total_bytes: Some(64 * gib),
            ram_used_bytes: Some(ram_gb * gib),
            cpu_utilization_percent: None,
            disk_total_bytes: Some(500 * gib),
            disk_available_bytes: Some(300 * gib),
            slots_total: 4,
            slots_used: slots,
            active_tasks: slots,
            queued_tasks: 0,
            active_downloads: 0,
            gpu_devices: Vec::new(),
        }
    }

    #[test]
    fn one_hour_stitches_db_backfill_and_ring_without_minute_overlap() {
        let base = 1_700_000_040_000_i64; // aligned to minute? let's align explicitly
        let m0 = floor_bucket_start_ms(base, TELEMETRY_BUCKET_MS);
        let m1 = m0 + TELEMETRY_BUCKET_MS;
        let m2 = m0 + 2 * TELEMETRY_BUCKET_MS;

        let b0 = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(m0 + 10_000, 4, Some(20.0), 16, 1),
        );
        // Minute m1 also exists in DB (e.g., flushed right before restart) AND in ring buffer:
        let b1 = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(m1 + 5_000, 6, Some(30.0), 18, 1),
        );
        let ring = vec![
            sample(m1 + 15_000, 8, Some(50.0), 20, 2),
            sample(m1 + 30_000, 10, Some(80.0), 22, 3),
            sample(m2 + 5_000, 12, Some(90.0), 24, 4),
        ];

        let points = build_telemetry_history_points(
            WorkerTelemetryHistoryWindow::OneHour,
            m0,
            m2 + 60_000,
            &[b0, b1],
            &WorkerTelemetryMemoryState {
                ring_samples: ring,
                pending_bucket: None,
            },
        );

        assert_eq!(points.len(), 4);
        assert_eq!(points[0].timestamp_ms, m0);
        assert_eq!(
            points[0].resolution,
            WorkerTelemetryPointResolution::Bucket1m
        );
        assert_eq!(points[1].timestamp_ms, m1 + 15_000);
        assert_eq!(points[1].resolution, WorkerTelemetryPointResolution::Raw15s);
        assert_eq!(points[3].timestamp_ms, m2 + 5_000);
        assert!(
            points
                .windows(2)
                .all(|w| w[0].timestamp_ms < w[1].timestamp_ms)
        );
    }

    #[test]
    fn six_hour_merges_pending_delta_into_same_minute_and_rolls_up_5m_exact_avg_max() {
        let r0 = floor_bucket_start_ms(1_700_000_000_000, 5 * TELEMETRY_BUCKET_MS);
        let m0 = r0;
        let m1 = r0 + TELEMETRY_BUCKET_MS;
        let r1 = r0 + 5 * TELEMETRY_BUCKET_MS;

        // Minute m0: DB has 1 sample (util 20%), pending delta has 1 sample (util 80%) -> exact avg 50%, max 80%.
        let db_m0 = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(m0 + 15_000, 4, Some(20.0), 10, 1),
        );
        let pending_m0 = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(m0 + 45_000, 12, Some(80.0), 30, 3),
        );
        // Minute m1 (same 5m window r0): DB has 1 sample (util 50%) -> 5m window avg = (20+80+50)/3 = 50.0, max = 80.0.
        let db_m1 = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(m1 + 10_000, 8, Some(50.0), 20, 2),
        );
        // Next 5m window r1: DB has 1 sample with CPU populated (future worker).
        let mut s_cpu = sample(r1 + 10_000, 6, Some(40.0), 16, 1);
        s_cpu.cpu_utilization_percent = Some(63.4);
        let db_r1 = WorkerTelemetryBucketRecord::from_sample("w1".into(), &s_cpu);

        let points = build_telemetry_history_points(
            WorkerTelemetryHistoryWindow::SixHours,
            r0,
            r1 + 60_000,
            &[db_m0, db_m1, db_r1],
            &WorkerTelemetryMemoryState {
                ring_samples: Vec::new(),
                pending_bucket: Some(pending_m0),
            },
        );

        assert_eq!(points.len(), 2);
        assert_eq!(points[0].timestamp_ms, r0);
        assert_eq!(
            points[0].resolution,
            WorkerTelemetryPointResolution::Rollup5m
        );
        assert_eq!(points[0].sample_count, 3);
        assert_eq!(points[0].gpu_utilization_percent_avg, Some(50.0));
        assert_eq!(points[0].gpu_utilization_percent_max, Some(80.0));
        assert_eq!(points[0].slots_used_max, 3);
        assert_eq!(points[0].cpu_utilization_percent_avg, None);

        assert_eq!(points[1].timestamp_ms, r1);
        assert_eq!(points[1].cpu_utilization_percent_avg, Some(63.4));
        assert_eq!(points[1].cpu_utilization_percent_max, Some(63.4));
    }

    #[test]
    fn capacity_peak_does_not_skew_hardware_averages() {
        let ts = floor_bucket_start_ms(1_700_000_000_000, TELEMETRY_BUCKET_MS) + 10_000;
        let mut bucket = WorkerTelemetryBucketRecord::from_sample(
            "w1".into(),
            &sample(ts, 8, Some(40.0), 16, 0),
        );
        bucket.record_capacity_peak(ts + 4_000, 4, 3, 2);
        let point = bucket.to_history_point(
            bucket.bucket_start_ms,
            WorkerTelemetryPointResolution::Bucket1m,
        );
        assert_eq!(point.gpu_utilization_percent_avg, Some(40.0));
        assert_eq!(point.slots_used_max, 3);
        assert_eq!(point.active_tasks_max, 2);
    }

    #[test]
    fn multi_gpu_heartbeat_merge_and_rollup_preserves_per_device_metrics() {
        use stravia_worker_contract::{
            AcceleratorBackend, GpuDeviceSnapshot, GpuDeviceTelemetry, StorageSnapshot,
        };

        let gib = 1024 * 1024 * 1024_u64;
        let hardware = HardwareSnapshot {
            os: "linux".into(),
            arch: "x86_64".into(),
            hostname: Some("dual-gpu".into()),
            cpu_model: "EPYC".into(),
            cpu_cores: 32,
            total_memory_bytes: 128 * gib,
            available_memory_bytes: 96 * gib,
            gpu_devices: vec![
                GpuDeviceSnapshot {
                    device_id: "gpu-0".into(),
                    vendor: "nvidia".into(),
                    name: "Tesla V100-SXM2-16GB".into(),
                    backend: AcceleratorBackend::Cuda,
                    total_vram_bytes: 16 * gib,
                    free_vram_bytes: 12 * gib,
                    driver_version: Some("550.54".into()),
                    unified_memory: false,
                },
                GpuDeviceSnapshot {
                    device_id: "gpu-1".into(),
                    vendor: "nvidia".into(),
                    name: "Tesla V100-SXM2-16GB".into(),
                    backend: AcceleratorBackend::Cuda,
                    total_vram_bytes: 16 * gib,
                    free_vram_bytes: 14 * gib,
                    driver_version: Some("550.54".into()),
                    unified_memory: false,
                },
            ],
            storage: StorageSnapshot {
                runtime_root_total_bytes: 1000 * gib,
                runtime_root_available_bytes: 600 * gib,
                state_dir_available_bytes: None,
            },
        };

        let r0 = floor_bucket_start_ms(1_700_000_000_000, 5 * TELEMETRY_BUCKET_MS);
        let s1 = WorkerTelemetrySample::from_heartbeat(
            r0 + 15_000,
            Some(&hardware),
            &TelemetrySnapshot {
                gpu_devices: vec![
                    GpuDeviceTelemetry {
                        device_id: "gpu-0".into(),
                        used_vram_bytes: 4 * gib,
                        free_vram_bytes: 12 * gib,
                        utilization_percent: Some(40),
                        temperature_celsius: Some(50),
                    },
                    GpuDeviceTelemetry {
                        device_id: "gpu-1".into(),
                        used_vram_bytes: 10 * gib,
                        free_vram_bytes: 6 * gib,
                        utilization_percent: Some(80),
                        temperature_celsius: Some(68),
                    },
                ],
                active_tasks: 2,
                queued_tasks: 0,
                active_downloads: 0,
                runtime_root_available_bytes: Some(590 * gib),
                available_memory_bytes: Some(80 * gib),
            },
            &[],
            2,
        );
        let s2 = WorkerTelemetrySample::from_heartbeat(
            r0 + 45_000,
            Some(&hardware),
            &TelemetrySnapshot {
                gpu_devices: vec![
                    GpuDeviceTelemetry {
                        device_id: "gpu-0".into(),
                        used_vram_bytes: 8 * gib,
                        free_vram_bytes: 8 * gib,
                        utilization_percent: Some(60),
                        temperature_celsius: Some(54),
                    },
                    GpuDeviceTelemetry {
                        device_id: "gpu-1".into(),
                        used_vram_bytes: 14 * gib,
                        free_vram_bytes: 2 * gib,
                        utilization_percent: Some(100),
                        temperature_celsius: Some(76),
                    },
                ],
                active_tasks: 3,
                queued_tasks: 1,
                active_downloads: 0,
                runtime_root_available_bytes: Some(588 * gib),
                available_memory_bytes: Some(76 * gib),
            },
            &[],
            3,
        );

        let b1 = WorkerTelemetryBucketRecord::from_sample("w1".into(), &s1);
        let b2 = WorkerTelemetryBucketRecord::from_sample("w1".into(), &s2);
        let points = build_telemetry_history_points(
            WorkerTelemetryHistoryWindow::SixHours,
            r0,
            r0 + 60_000,
            &[b1],
            &WorkerTelemetryMemoryState {
                ring_samples: Vec::new(),
                pending_bucket: Some(b2),
            },
        );

        assert_eq!(points.len(), 1);
        assert_eq!(points[0].vram_total_bytes, Some(32 * gib));
        assert_eq!(points[0].vram_used_bytes_avg, Some(18 * gib));
        assert_eq!(points[0].gpu_devices.len(), 2);

        let g0 = &points[0].gpu_devices[0];
        assert_eq!(g0.device_id, "gpu-0");
        assert_eq!(g0.vram_total_bytes, Some(16 * gib));
        assert_eq!(g0.vram_used_bytes_avg, Some(6 * gib));
        assert_eq!(g0.vram_used_bytes_max, Some(8 * gib));
        assert_eq!(g0.gpu_utilization_percent_avg, Some(50.0));
        assert_eq!(g0.gpu_utilization_percent_max, Some(60.0));
        assert_eq!(g0.gpu_temperature_celsius_avg, Some(52.0));
        assert_eq!(g0.gpu_temperature_celsius_max, Some(54.0));

        let g1 = &points[0].gpu_devices[1];
        assert_eq!(g1.device_id, "gpu-1");
        assert_eq!(g1.vram_used_bytes_avg, Some(12 * gib));
        assert_eq!(g1.vram_used_bytes_max, Some(14 * gib));
        assert_eq!(g1.gpu_utilization_percent_avg, Some(90.0));
        assert_eq!(g1.gpu_utilization_percent_max, Some(100.0));
        assert_eq!(g1.gpu_temperature_celsius_avg, Some(72.0));
        assert_eq!(g1.gpu_temperature_celsius_max, Some(76.0));
    }
}
