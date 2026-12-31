//! 托管资源的逻辑占用。始终维护计数，使后期开启 Debug 也能看到现存对象。
//! 字节来自调用方已有预算或缓冲长度，不代表 allocator 或进程 RSS。

use std::collections::BTreeMap;
use std::sync::{
    Arc, LazyLock, Weak,
    atomic::{AtomicU64, Ordering},
};

use parking_lot::Mutex;
use serde::Serialize;

static RESOURCES: LazyLock<Mutex<Vec<Weak<Usage>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

struct Usage {
    resource: &'static str,
    domain: &'static str,
    items: AtomicU64,
    bytes: AtomicU64,
}

#[derive(Clone)]
pub struct ResourceUsage(Arc<Usage>);

impl ResourceUsage {
    pub fn new(resource: &'static str, domain: &'static str) -> Self {
        let usage = Arc::new(Usage {
            resource,
            domain,
            items: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        });
        let mut resources = RESOURCES.lock();
        resources.retain(|resource| resource.strong_count() > 0);
        resources.push(Arc::downgrade(&usage));
        Self(usage)
    }

    pub fn lease(&self, items: u64, bytes: u64) -> ResourceLease {
        self.0.items.fetch_add(items, Ordering::Relaxed);
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        ResourceLease {
            usage: self.clone(),
            items,
            bytes,
        }
    }

    pub(crate) fn items(&self) -> u64 {
        self.0.items.load(Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn totals(&self) -> (u64, u64) {
        (self.items(), self.0.bytes.load(Ordering::Relaxed))
    }
}

/// 随真实资源移动，错误、取消与拒收均通过 Drop 释放记账。
pub struct ResourceLease {
    usage: ResourceUsage,
    items: u64,
    bytes: u64,
}

impl ResourceLease {
    pub fn resize(&mut self, items: u64, bytes: u64) {
        adjust(&self.usage.0.items, self.items, items);
        adjust(&self.usage.0.bytes, self.bytes, bytes);
        self.items = items;
        self.bytes = bytes;
    }
}

fn adjust(counter: &AtomicU64, previous: u64, current: u64) {
    if current >= previous {
        counter.fetch_add(current - previous, Ordering::Relaxed);
    } else {
        counter.fetch_sub(previous - current, Ordering::Relaxed);
    }
}

impl Drop for ResourceLease {
    fn drop(&mut self) {
        self.usage.0.items.fetch_sub(self.items, Ordering::Relaxed);
        self.usage.0.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Clone, Serialize)]
pub(super) struct ResourcePoint {
    pub resource: &'static str,
    pub domain: &'static str,
    pub items: u64,
    pub logical_bytes: u64,
}

pub(super) fn snapshot() -> Vec<ResourcePoint> {
    let mut totals = BTreeMap::<(&'static str, &'static str), (u64, u64)>::new();
    RESOURCES.lock().retain(|source| {
        let Some(usage) = source.upgrade() else {
            return false;
        };
        let total = totals.entry((usage.resource, usage.domain)).or_default();
        total.0 = total.0.saturating_add(usage.items.load(Ordering::Relaxed));
        total.1 = total.1.saturating_add(usage.bytes.load(Ordering::Relaxed));
        true
    });
    totals
        .into_iter()
        .map(
            |((resource, domain), (items, logical_bytes))| ResourcePoint {
                resource,
                domain,
                items,
                logical_bytes,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_aggregates_live_leases_by_resource_and_domain() {
        let first = ResourceUsage::new("lease_snapshot_test", "shared");
        let second = ResourceUsage::new("lease_snapshot_test", "shared");
        let other = ResourceUsage::new("lease_snapshot_test", "other");
        let mut lease = first.lease(1, 1024);
        let retained = second.lease(2, 512);
        let _other = other.lease(5, 4096);
        let totals = || {
            snapshot()
                .into_iter()
                .filter(|point| point.resource == "lease_snapshot_test" && point.domain == "shared")
                .map(|point| (point.items, point.logical_bytes))
                .collect::<Vec<_>>()
        };
        assert_eq!(totals(), [(3, 1536)]);
        lease.resize(2, 256);
        drop(second);
        assert_eq!(totals(), [(4, 768)]);
        drop(retained);
        assert_eq!(totals(), [(2, 256)]);
        drop(lease);
        drop(first);
        assert!(totals().is_empty());
    }
}
