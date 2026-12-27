use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A shareable deadline. Every clone observes the same instant, so a
/// renewal in one layer extends waiters in all layers. `renew` pushes the
/// deadline out by the TTL it was created with; `fixed` deadlines have a zero
/// TTL and never renew.
#[derive(Clone, Debug)]
pub struct Deadline(Arc<DeadlineState>, Option<Arc<tokio::sync::Notify>>);

#[derive(Debug)]
struct DeadlineState {
    at: Mutex<Instant>,
    ttl: Duration,
    clock: Clock,
    notify: tokio::sync::Notify,
}

#[derive(Debug)]
enum Clock {
    System,
    Tokio,
}

impl Clock {
    fn now(&self) -> Instant {
        match self {
            Self::System => Instant::now(),
            Self::Tokio => tokio::time::Instant::now().into_std(),
        }
    }
}

impl Deadline {
    /// Create a renewable deadline `ttl` from now. Each `renew` re-arms it for
    /// another `ttl`, turning the deadline into an idle timeout.
    pub fn from_now(ttl: Duration) -> Self {
        Self::new(Instant::now() + ttl, ttl, Clock::System)
    }

    /// An absolute deadline that `renew` never extends.
    pub fn fixed(at: Instant) -> Self {
        Self::new(at, Duration::ZERO, Clock::System)
    }

    /// A non-renewable deadline measured by the Tokio clock.
    pub fn fixed_after(duration: Duration) -> Self {
        let clock = Clock::Tokio;
        Self::new(clock.now() + duration, Duration::ZERO, clock)
    }

    fn new(at: Instant, ttl: Duration, clock: Clock) -> Self {
        Self(
            Arc::new(DeadlineState {
                at: Mutex::new(at),
                ttl,
                clock,
                notify: tokio::sync::Notify::new(),
            }),
            None,
        )
    }

    /// A deadline that never fires (useful for unit tests / health probes).
    pub fn never() -> Self {
        Self::from_now(Duration::from_secs(86400 * 365 * 100))
    }

    /// Attach an observer to this clone only; the shared deadline is unchanged.
    pub fn with_upstream_activity(&self, activity: Arc<tokio::sync::Notify>) -> Self {
        Self(self.0.clone(), Some(activity))
    }

    /// Signal receipt of upstream data, independently of deadline renewal.
    pub fn upstream_activity(&self) {
        if let Some(activity) = &self.1 {
            activity.notify_one();
        }
    }

    /// The absolute `Instant` the deadline currently fires at.
    pub fn at(&self) -> Instant {
        *self.0.at.lock().unwrap()
    }

    /// Returns `true` if the deadline has already passed.
    pub fn is_exceeded(&self) -> bool {
        self.0.clock.now() > self.at()
    }

    /// How much time remains. Returns zero if already exceeded.
    pub fn remaining(&self) -> Duration {
        self.at().saturating_duration_since(self.0.clock.now())
    }

    /// Extend the deadline to `now + ttl` when that lies beyond the current
    /// instant. No-op for `fixed` deadlines.
    pub fn renew(&self) {
        if self.0.ttl.is_zero() {
            return;
        }
        let mut at = self.0.at.lock().unwrap();
        *at = (*at).max(self.0.clock.now() + self.0.ttl);
        drop(at);
        self.0.notify.notify_waiters();
    }

    /// Move the deadline to an absolute instant. The renewal TTL is kept.
    pub fn reset(&self, at: Instant) {
        *self.0.at.lock().unwrap() = at;
        self.0.notify.notify_waiters();
    }

    /// Resolve once the deadline passes. Waiters re-read the shared instant
    /// after each wake, so a renewal or reset while sleeping re-arms the wait
    /// instead of firing at a stale instant.
    pub async fn wait(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // Register the waiter before reading `at`: `notify_waiters` stores
            // no permit, so an unregistered renewal or reset between the read
            // and the first poll would otherwise be lost.
            notified.as_mut().enable();
            let at = self.at();
            let now = self.0.clock.now();
            if now >= at {
                return;
            }
            tokio::select! {
                biased;
                // For system-clock deadlines, a paused Tokio clock may have
                // advanced independently; sleep for the remaining duration.
                _ = tokio::time::sleep(at.duration_since(now)) => {}
                () = notified => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clones_share_the_same_instant() {
        let deadline = Deadline::from_now(Duration::from_secs(60));
        let clone = deadline.clone();
        let target = Instant::now() + Duration::from_secs(5);
        clone.reset(target);
        assert_eq!(deadline.at(), target);
    }

    #[tokio::test]
    async fn renew_extends_by_ttl() {
        let ttl = Duration::from_secs(60);
        let deadline = Deadline::from_now(ttl);
        deadline.reset(Instant::now() + Duration::from_secs(30));
        let original = deadline.at();
        let earliest = Instant::now() + ttl;
        deadline.renew();
        assert!(deadline.at() > original);
        assert!(deadline.at() >= earliest);
    }

    #[tokio::test]
    async fn upstream_activity_is_scoped_to_the_observed_clone() {
        let root = Deadline::from_now(Duration::from_secs(60));
        let a = Arc::new(tokio::sync::Notify::new());
        let b = Arc::new(tokio::sync::Notify::new());
        let scoped_a = root.with_upstream_activity(a.clone());
        let scoped_b = root.with_upstream_activity(b.clone());
        let mut notified_a = std::pin::pin!(a.notified());
        let mut notified_b = std::pin::pin!(b.notified());
        assert!(futures::poll!(notified_a.as_mut()).is_pending());
        assert!(futures::poll!(notified_b.as_mut()).is_pending());

        root.renew();
        root.upstream_activity();
        scoped_a.renew();
        scoped_b.renew();
        assert!(futures::poll!(notified_a.as_mut()).is_pending());
        assert!(futures::poll!(notified_b.as_mut()).is_pending());

        scoped_a.clone().upstream_activity();
        assert!(futures::poll!(notified_a.as_mut()).is_ready());
        assert!(futures::poll!(notified_b.as_mut()).is_pending());
        scoped_b.upstream_activity();
        assert!(futures::poll!(notified_b.as_mut()).is_ready());
    }

    #[tokio::test]
    async fn fixed_deadline_never_renews() {
        let at = Instant::now() + Duration::from_millis(50);
        let deadline = Deadline::fixed(at);
        deadline.renew();
        assert_eq!(deadline.at(), at);
    }

    #[tokio::test(start_paused = true)]
    async fn fixed_after_uses_tokio_time_and_does_not_renew() {
        let ttl = Duration::from_secs(60);
        let deadline = Deadline::fixed_after(ttl);
        let mut waiting = std::pin::pin!(deadline.wait());
        assert!(futures::poll!(waiting.as_mut()).is_pending());

        tokio::time::advance(ttl - Duration::from_secs(1)).await;
        deadline.renew();
        assert_eq!(deadline.remaining(), Duration::from_secs(1));
        assert!(futures::poll!(waiting.as_mut()).is_pending());

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(deadline.is_exceeded());
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the elapsed Tokio deadline should fire");
    }

    #[tokio::test]
    async fn wait_resolves_after_silence_expires() {
        let deadline = Deadline::from_now(Duration::from_millis(30));
        tokio::time::timeout(Duration::from_secs(2), deadline.wait())
            .await
            .expect("deadline should fire");
        assert!(deadline.is_exceeded());
        assert_eq!(deadline.remaining(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_rearms_on_renewal() {
        let deadline = Deadline::from_now(Duration::from_secs(60));
        deadline.reset(Instant::now() + Duration::from_secs(10));
        let original = deadline.at();
        let mut waiting = std::pin::pin!(deadline.wait());
        assert!(futures::poll!(waiting.as_mut()).is_pending());

        deadline.clone().renew();
        assert!(deadline.at() > original);
        // 只推进旧 Tokio timer；共享 std::time 截止时间仍在未来。
        // 不要求 renewal task 必须在繁忙机器上的几十毫秒内获得调度。
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        assert!(!deadline.is_exceeded());

        deadline.reset(Instant::now() - Duration::from_millis(1));
        waiting.await;
        assert!(deadline.is_exceeded());
    }

    #[tokio::test]
    async fn wait_respects_reset_to_earlier_instant() {
        let deadline = Deadline::from_now(Duration::from_secs(60));
        let shorter = deadline.clone();
        let (ready, pending) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let mut waiting = std::pin::pin!(shorter.wait());
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            ready.send(()).unwrap();
            waiting.await;
        });
        pending.await.expect("waiter armed");
        deadline.reset(Instant::now() - Duration::from_millis(1));
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("reset must wake the waiter")
            .expect("waiter panicked");
        assert!(deadline.is_exceeded());
    }

    #[tokio::test]
    async fn never_does_not_fire() {
        let deadline = Deadline::never();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), deadline.wait())
                .await
                .is_err()
        );
        assert!(!deadline.is_exceeded());
    }
}
