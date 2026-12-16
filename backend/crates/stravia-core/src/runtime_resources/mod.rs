//! 实例本地的常驻资源监控，独立于请求性能录制。

mod history;
mod sampler;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::CancellationToken;

use self::history::History;
use self::sampler::Sampler;
use crate::data_paths::DataPaths;

const SAMPLE_MS: i64 = 5_000;

/// 滚动时间窗口，分别为最近一小时、24 小时和 30 天。
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceRange {
    #[default]
    Hour,
    Day,
    Month,
}

/// 最近一次采样时的主机信息。运行时间从服务进程启动起算。
#[derive(Clone, Debug, Default, Serialize)]
pub struct ResourceInfo {
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub logical_cpus: usize,
    pub memory_total_bytes: Option<u64>,
    pub data_disk_available_bytes: Option<u64>,
    pub container: bool,
    pub uptime_secs: u64,
}

// 同一字段表定义响应和聚合数组的对应关系。调整顺序须更新历史文件版本。
macro_rules! readings {
    ($($field:ident),+ $(,)?) => {
        /// CPU 为整机容量百分比，速率为字节/秒；不可用指标为 `None`，不计入平均值。
        #[derive(Clone, Copy, Debug, Default, Serialize)]
        pub struct Readings {
            $(pub $field: Option<f64>,)+
        }

        impl Readings {
            fn values(self) -> [Option<f64>; 10] {
                [$(self.$field),+]
            }

            fn from_values([$($field),+]: [Option<f64>; 10]) -> Self {
                Self { $($field),+ }
            }
        }
    };
}

readings!(
    host_cpu_percent,
    service_cpu_percent,
    host_memory_bytes,
    service_memory_bytes,
    host_read_bps,
    host_write_bps,
    service_read_bps,
    service_write_bps,
    host_rx_bps,
    host_tx_bps,
);

/// 原始采样时间或聚合桶起点（Unix 毫秒）。小时窗口的原始点不重复返回峰值。
#[derive(Debug, Serialize)]
pub struct ResourcePoint {
    pub at: i64,
    pub avg: Readings,
    pub peak: Option<Readings>,
}

/// 同一次采样的实例状态与按时间升序排列的历史。时间戳和间隔均以毫秒计。
#[derive(Debug, Serialize)]
pub struct ResourceSnapshot {
    pub info: ResourceInfo,
    pub version: &'static str,
    pub interval_ms: i64,
    pub sampled_at: i64,
    pub current: Readings,
    pub points: Vec<ResourcePoint>,
}

#[derive(Default)]
pub(crate) struct RuntimeResources(RwLock<History>);

impl RuntimeResources {
    pub(crate) fn snapshot(&self, range: ResourceRange) -> Option<ResourceSnapshot> {
        self.0.read().snapshot(range)
    }

    pub(crate) async fn run(self: Arc<Self>, root: PathBuf, cancellation: CancellationToken) {
        if cancellation.is_cancelled() {
            return;
        }
        let init = tokio::task::spawn_blocking(move || {
            let dir = DataPaths::new(&root).diagnostics();
            let history = History::load(&dir, chrono::Utc::now().timestamp_millis());
            (Sampler::new(&root), dir, history)
        });
        let (mut sampler, mut diagnostics, history) = match init.await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "runtime resource sampler initialization failed");
                return;
            }
        };
        *self.0.write() = history;
        let mut interval = tokio::time::interval(Duration::from_millis(SAMPLE_MS as u64));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                _ = interval.tick() => {}
            }
            // 串行转交采集器，不长期占用 blocking 线程，也不在读写锁内执行 I/O。
            let resources = Arc::clone(&self);
            let task = tokio::task::spawn_blocking(move || {
                let (info, readings) = sampler.sample();
                let at = chrono::Utc::now().timestamp_millis();
                let checkpoint = resources.0.write().record(at, info, readings);
                if let Some(checkpoint) = checkpoint {
                    checkpoint.save(&diagnostics);
                }
                (sampler, diagnostics)
            });
            match task.await {
                Ok(next) => (sampler, diagnostics) = next,
                Err(error) => {
                    tracing::warn!(%error, "runtime resource sampler stopped");
                    return;
                }
            }
        }
        let checkpoint = self.0.read().checkpoint();
        if let Some(checkpoint) = checkpoint
            && let Err(error) =
                tokio::task::spawn_blocking(move || checkpoint.save(&diagnostics)).await
        {
            tracing::warn!(%error, "runtime resource shutdown checkpoint failed");
        }
    }
}
