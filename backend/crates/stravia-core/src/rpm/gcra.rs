//! 出站连续 GCRA；调用方在同一协调锁内先检查所有桶，再推进 TAT。
use std::time::Duration;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Bucket {
    tat: Option<Instant>,
    pub(super) pending: usize,
    pub(super) confirmed: usize,
    pub(super) recovered: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Rate {
    pub(super) rpm: f64,
    interval: Duration,
    burst: u32,
}

pub(crate) const SLOW_START_WINDOW: Duration = Duration::from_secs(30);

pub(crate) fn active_recovery(since: Option<Instant>, now: Instant) -> Option<Instant> {
    since.filter(|t| now.saturating_duration_since(*t) < SLOW_START_WINDOW)
}

pub(crate) fn ramp(elapsed: Duration) -> f64 {
    0.20 + 0.80 * (elapsed.as_secs_f64() / SLOW_START_WINDOW.as_secs_f64()).min(1.0)
}

impl Rate {
    pub(super) fn new(limit: i32, ratio: f64) -> Self {
        let rpm = f64::from(limit.max(1)) * ratio;
        // 允许很小的并发对（重定向、Worker 预留），通常为六秒的额度，最高 60。
        // 1/2/20/1000 RPM 对应 1/2/2/60；恢复使用浮点速率，不会取整断流。
        let burst = ((rpm / 10.0).ceil() as u32)
            .clamp(2, 60)
            .min((rpm.ceil() as u32).max(1));
        Self {
            rpm,
            interval: Duration::from_nanos((60_000_000_000.0 / rpm).ceil() as u64),
            burst,
        }
    }
}

impl Bucket {
    pub(super) fn rate(&self, limit: i32, now: Instant) -> Rate {
        Rate::new(
            limit,
            self.recovered
                .map_or(1.0, |t| ramp(now.saturating_duration_since(t))),
        )
    }
    pub(super) fn pressure(&self, rate: Rate, now: Instant) -> f64 {
        let debt = self
            .tat
            .map_or(Duration::ZERO, |t| t.saturating_duration_since(now));
        (debt.as_secs_f64() / rate.interval.as_secs_f64() + self.pending as f64)
            / f64::from((rate.burst - 1).max(1))
    }
    pub(super) fn blocked_until(
        &self,
        limit: i32,
        occupied: usize,
        now: Instant,
    ) -> Option<Instant> {
        let rate = self.rate(limit, now);
        if occupied >= rate.burst as usize {
            return Some(now + rate.interval);
        }
        let allowance = rate.interval * (rate.burst - 1 - occupied as u32);
        self.tat?.checked_sub(allowance).filter(|at| *at > now)
    }
    pub(super) fn commit(&mut self, limit: i32, now: Instant) {
        self.tat = Some(self.tat.unwrap_or(now).max(now) + self.rate(limit, now).interval);
    }
    pub(super) fn reset(&mut self) {
        self.tat = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_rates_and_slow_start_are_continuous() {
        let now = Instant::now();
        for (rpm, burst, ms) in [(20, 2, 3000), (1000, 60, 60)] {
            let mut b = Bucket::default();
            for _ in 0..burst {
                assert_eq!(b.blocked_until(rpm, 0, now), None);
                b.commit(rpm, now);
            }
            assert_eq!(
                b.blocked_until(rpm, 0, now),
                Some(now + Duration::from_millis(ms))
            );
        }
        let mut b = Bucket {
            recovered: Some(now),
            ..Default::default()
        };
        assert_eq!(Rate::new(0, 1.0).burst, 1);
        assert_eq!(b.rate(1000, now).burst, 20);
        assert_eq!(b.rate(1000, now + SLOW_START_WINDOW).burst, 60);
        assert_eq!(b.rate(20, now).rpm, 4.0);
        assert_eq!(b.rate(20, now).interval, Duration::from_secs(15));
        assert_eq!(b.rate(20, now + Duration::from_secs(30)).rpm, 20.0);
        b.commit(20, now);
        assert!(b.pressure(b.rate(20, now), now) >= 0.80);
        assert!(
            b.blocked_until(20, 0, now + Duration::from_secs(15))
                .is_none()
        );
    }
}
