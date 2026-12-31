//! 单实例累计计数，按调度事件而非根请求计数；快照不要求跨字段原子一致。
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub(crate) struct Counters {
    pub provider_busy: AtomicU64,
    pub destination_busy: AtomicU64,
    pub queue_full: AtomicU64,
    pub exhausted: AtomicU64,
    pub interrupted: AtomicU64,
    pub woke: AtomicU64,
    pub spill: AtomicU64,
    pub hit: AtomicU64,
    pub migrate: AtomicU64,
    pub wait: AtomicU64,
    pub switched: AtomicU64,
    pub probe: AtomicU64,
}

impl super::RouteScheduler {
    /// 每次准入受阻、排队唤醒或选路决策各计一次。读取不获取调度锁，也不访问存储。
    pub fn metrics_snapshot(&self) -> serde_json::Value {
        let c = &self.policy.counters;
        serde_json::json!({
            "rpm_reject_total": {"provider": c.provider_busy.load(Relaxed), "destination": c.destination_busy.load(Relaxed)},
            "rpm_queue_outcome_total": {"full": c.queue_full.load(Relaxed), "exhausted": c.exhausted.load(Relaxed), "interrupted": c.interrupted.load(Relaxed), "woke": c.woke.load(Relaxed)},
            "fresh_soft_waterline_spill_total": c.spill.load(Relaxed),
            "affiliated_routing_total": {"hit": c.hit.load(Relaxed), "migrate": c.migrate.load(Relaxed), "wait": c.wait.load(Relaxed)},
            "peak_ewma_switch_total": c.switched.load(Relaxed),
            "peak_ewma_probe_total": c.probe.load(Relaxed),
        })
    }
}
