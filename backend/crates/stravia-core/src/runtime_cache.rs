//! 可丢弃派生值缓存；全部类别共享预算，缓存不成为业务权威。

use std::{sync::Arc, time::Duration};

mod local;
mod policy;
mod s3_fifo;

const KIB: usize = 1024;
const ENTRY_OVERHEAD: usize = 256;

#[derive(Clone)]
pub struct RuntimeCache {
    backend: Arc<local::LocalCache>,
}

impl RuntimeCache {
    pub fn local(capacity_bytes: usize) -> Self {
        Self {
            backend: Arc::new(local::LocalCache::new(capacity_bytes)),
        }
    }

    pub async fn get<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
    ) -> Option<Arc<T>> {
        self.get_local(domain, key)
    }

    pub(crate) fn get_local<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
    ) -> Option<Arc<T>> {
        self.backend.get(domain, key)
    }

    /// 增量重放只借用父窗口，不提升其淘汰优先级。
    pub(crate) fn peek_local<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
    ) -> Option<Arc<T>> {
        self.backend.lookup(domain, key, false)
    }

    pub fn can_admit<T>(&self, domain: &'static str, key: &str, estimated_bytes: usize) -> bool {
        self.backend
            .admission_weight::<T>(domain, key, estimated_bytes)
            .is_some()
    }

    pub async fn put<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
        value: Arc<T>,
        estimated_bytes: usize,
        ttl: Duration,
    ) {
        if !ttl.is_zero() {
            self.backend.put(domain, key, value, estimated_bytes, ttl);
        }
    }

    pub async fn remove(&self, domain: &'static str, key: &str) {
        self.backend.remove(domain, key);
    }
}

#[cfg(test)]
mod tests;
