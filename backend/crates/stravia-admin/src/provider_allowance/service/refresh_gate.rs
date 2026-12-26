use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, SemaphorePermit};

pub(super) struct RefreshGate {
    global: Semaphore,
    channels: Mutex<HashMap<(String, String), Weak<Semaphore>>>,
}

impl RefreshGate {
    pub(super) fn new() -> Self {
        Self {
            global: Semaphore::new(8),
            channels: Mutex::default(),
        }
    }

    // 先等渠道配额，避免单一渠道的队列占满全局槽位。任务取消时自动归还两层许可。
    pub(super) async fn enter(
        &self,
        key: (String, String),
    ) -> Result<(OwnedSemaphorePermit, SemaphorePermit<'_>), tokio::sync::AcquireError> {
        let channel = {
            let mut channels = self.channels.lock().await;
            channels.retain(|_, gate| gate.strong_count() > 0);
            if let Some(gate) = channels.get(&key).and_then(Weak::upgrade) {
                gate
            } else {
                let gate = Arc::new(Semaphore::new(2));
                channels.insert(key, Arc::downgrade(&gate));
                gate
            }
        };
        Ok((channel.acquire_owned().await?, self.global.acquire().await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[tokio::test]
    async fn channels_share_global_capacity_and_release_on_drop() {
        let gate = RefreshGate::new();
        let key = |n: u8| ("vendor".into(), n.to_string());
        let mut permits = Vec::new();
        for n in 0..4 {
            for _ in 0..2 {
                permits.push(gate.enter(key(n)).now_or_never().unwrap().unwrap());
            }
            assert!(gate.enter(key(n)).now_or_never().is_none());
        }
        assert!(gate.enter(key(4)).now_or_never().is_none());
        drop(permits.pop());
        assert!(gate.enter(key(4)).now_or_never().unwrap().is_ok());
    }
}
