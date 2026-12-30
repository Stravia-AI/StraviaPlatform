use std::{
    any::Any,
    collections::{BTreeSet, HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::Arc,
    time::Duration,
};

#[cfg(not(test))]
use std::time::Instant;
#[cfg(test)]
use tokio::time::Instant;

use parking_lot::{Mutex, RwLock};

use super::{
    ENTRY_OVERHEAD, KIB,
    policy::{self, CLASS_COUNT, CacheClass},
    s3_fifo::{S3Fifo, Uses},
};
use crate::performance::{ResourceLease, ResourceUsage};

pub(super) struct LocalCache {
    // 命中只读类别桶。淘汰、覆盖、过期的业务对象在 mutation 锁外同步释放。
    values: [RwLock<HashMap<u64, Arc<LocalEntry>>>; CLASS_COUNT],
    mutation: Mutex<Ledger>,
    capacity_bytes: usize,
}

struct LocalEntry {
    domain: &'static str,
    key: Box<str>,
    value: Arc<dyn Any + Send + Sync>,
    expires_at: Instant,
    _usage: ResourceLease,
    uses: Arc<Uses>,
    weight: usize,
}

struct Ledger {
    usage: [usize; CLASS_COUNT],
    queues: [S3Fifo; CLASS_COUNT],
    expiry: BTreeSet<(Instant, usize, u64)>,
    domains: HashMap<&'static str, ResourceUsage>,
}

fn local_hash(domain: &str, key: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    domain.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

impl LocalCache {
    pub(super) fn new(capacity_bytes: usize) -> Self {
        Self {
            values: std::array::from_fn(|_| RwLock::new(HashMap::new())),
            mutation: Mutex::new(Ledger {
                usage: [0; CLASS_COUNT],
                queues: std::array::from_fn(|_| S3Fifo::new(capacity_bytes)),
                expiry: BTreeSet::new(),
                domains: HashMap::new(),
            }),
            capacity_bytes,
        }
    }

    pub(super) fn get<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
    ) -> Option<Arc<T>> {
        self.lookup(domain, key, true)
    }

    pub(super) fn lookup<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
        promote: bool,
    ) -> Option<Arc<T>> {
        let class = CacheClass::for_domain(domain).index();
        let hash = local_hash(domain, key);
        let entry = self.values[class].read().get(&hash).cloned()?;
        if entry.domain != domain || entry.key.as_ref() != key {
            return None;
        }
        if Instant::now() >= entry.expires_at {
            let mut dropped = Vec::new();
            {
                let mut ledger = self.mutation.lock();
                // 等待锁期间可能已刷新同键值，不能删除替换后的新条目。
                let is_same = self.values[class]
                    .read()
                    .get(&hash)
                    .is_some_and(|current| Arc::ptr_eq(current, &entry));
                if is_same {
                    self.remove_indexed(&mut ledger, class, hash, &mut dropped);
                }
            }
            drop(dropped);
            return None;
        }
        if promote {
            entry.uses.hit();
        }
        Arc::clone(&entry.value).downcast::<T>().ok()
    }

    pub(super) fn admission_weight<T>(
        &self,
        domain: &str,
        key: &str,
        value_bytes: usize,
    ) -> Option<usize> {
        let bytes = value_bytes
            .max(std::mem::size_of::<T>())
            .checked_add(key.len())?
            .checked_add(domain.len())?
            .checked_add(ENTRY_OVERHEAD)?;
        if self.capacity_bytes < KIB || bytes > self.capacity_bytes {
            return None;
        }
        // 仍按 KiB 向上记账，最后不足一整 KiB 的预算也可由单条用满。
        Some(
            bytes
                .div_ceil(KIB)
                .saturating_mul(KIB)
                .min(self.capacity_bytes),
        )
    }

    pub(super) fn put<T: Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
        value: Arc<T>,
        estimated_bytes: usize,
        ttl: Duration,
    ) {
        if ttl.is_zero() {
            return;
        }
        let Some(weight_bytes) = self.admission_weight::<T>(domain, key, estimated_bytes) else {
            return;
        };
        let Some(expires_at) = Instant::now().checked_add(ttl) else {
            return;
        };
        let class = CacheClass::for_domain(domain);
        let index = class.index();
        let hash = local_hash(domain, key);
        // 保护份额仍按完整 KiB 分配；不足一条的份额不能阻止高优先级类回收。
        // 仅独占整池的条目可能携带尾部零头，此时 weight 与 capacity 同步取整。
        let capacity = self.capacity_bytes / KIB;
        let weight = weight_bytes / KIB;
        let mut dropped = Vec::new();
        {
            let mut ledger = self.mutation.lock();
            self.purge_expired(&mut ledger, Instant::now(), &mut dropped);
            if Instant::now() >= expires_at {
                return;
            }

            let old = self.values[index].read().get(&hash).cloned();
            // hash 只是索引；碰撞不能覆盖另一个完整身份。
            if old
                .as_ref()
                .is_some_and(|entry| entry.domain != domain || entry.key.as_ref() != key)
            {
                return;
            }
            let mut prospective = ledger.usage;
            if let Some(entry) = &old {
                prospective[index] -= entry.weight;
            }
            if !policy::can_admit(capacity, &prospective, class, weight) {
                return;
            }

            // 无压力刷新保留队列位置和热度。压力淘汰时先排除同键旧值。
            if let Some(entry) = &old {
                if prospective.iter().sum::<usize>() > capacity - weight {
                    self.remove_indexed(&mut ledger, index, hash, &mut dropped);
                } else {
                    ledger.usage = prospective;
                    ledger.expiry.remove(&(entry.expires_at, index, hash));
                }
            }
            while ledger.usage.iter().sum::<usize>() > capacity - weight {
                let Some(victim) = policy::victim_class(capacity, &ledger.usage, class, weight)
                else {
                    return;
                };
                let victim_index = victim.index();
                let victim_hash = ledger.queues[victim_index]
                    .evict_one()
                    .expect("nonempty victim class");
                self.remove_value(&mut ledger, victim_index, victim_hash, &mut dropped);
            }
            let usage = ledger
                .domains
                .entry(domain)
                .or_insert_with(|| ResourceUsage::new("runtime_cache_local_estimate", domain));
            let entry = Arc::new(LocalEntry {
                domain,
                key: key.into(),
                value,
                expires_at,
                _usage: usage.lease(1, weight_bytes as u64),
                weight,
                uses: ledger.queues[index].put(hash, weight_bytes as u64),
            });
            if let Some(prev) = self.values[index].write().insert(hash, entry) {
                dropped.push(prev);
            }
            ledger.usage[index] += weight;
            ledger.expiry.insert((expires_at, index, hash));
        }
        drop(dropped);
    }

    pub(super) fn remove(&self, domain: &'static str, key: &str) {
        let index = CacheClass::for_domain(domain).index();
        let hash = local_hash(domain, key);
        let mut dropped = Vec::new();
        {
            let mut ledger = self.mutation.lock();
            let matches = self.values[index]
                .read()
                .get(&hash)
                .is_some_and(|entry| entry.domain == domain && entry.key.as_ref() == key);
            if matches {
                self.remove_indexed(&mut ledger, index, hash, &mut dropped);
            }
        }
        drop(dropped);
    }

    fn remove_indexed(
        &self,
        ledger: &mut Ledger,
        index: usize,
        hash: u64,
        dropped: &mut Vec<Arc<LocalEntry>>,
    ) {
        ledger.queues[index].remove(hash);
        self.remove_value(ledger, index, hash, dropped);
    }

    fn remove_value(
        &self,
        ledger: &mut Ledger,
        index: usize,
        hash: u64,
        dropped: &mut Vec<Arc<LocalEntry>>,
    ) {
        let prev = self.values[index]
            .write()
            .remove(&hash)
            .expect("indexed cache value");
        ledger.usage[index] -= prev.weight;
        ledger.expiry.remove(&(prev.expires_at, index, hash));
        dropped.push(prev);
    }

    fn purge_expired(&self, ledger: &mut Ledger, now: Instant, dropped: &mut Vec<Arc<LocalEntry>>) {
        while let Some(&(expires_at, index, hash)) = ledger.expiry.first() {
            if expires_at > now {
                break;
            }
            self.remove_indexed(ledger, index, hash, dropped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(60);

    #[test]
    fn local_accounting_follows_shared_cache_owner_lifetime() {
        let cache = Arc::new(LocalCache::new(KIB));
        let shared = Arc::clone(&cache);
        let value = Arc::new(String::from("retained"));
        cache.put("generation.catalog", "a", Arc::clone(&value), 8, TTL);
        let usage = cache.mutation.lock().domains["generation.catalog"].clone();
        assert_eq!(usage.totals(), (1, KIB as u64));
        drop(cache);
        assert_eq!(
            shared.get::<String>("generation.catalog", "a").as_deref(),
            Some(value.as_ref())
        );
        assert_eq!(usage.totals(), (1, KIB as u64));
        drop(shared);
        assert_eq!(Arc::strong_count(&value), 1);
        assert_eq!(usage.totals(), (0, 0));
    }

    #[test]
    fn hot_small_shard_can_be_reclaimed() {
        let cache = LocalCache::new(100 * KIB);
        // 热借用条目位于未达到 small 队列阈值的类别，提升后仍须能从 main 淘汰。
        cache.put(
            "credential_mappings",
            "large",
            Arc::new(1u64),
            91 * KIB,
            TTL,
        );
        // Catalog 的保护量为 7 KiB，借到 8 KiB 仍低于 small 阈值。
        cache.put("generation.catalog", "hot", Arc::new(2u64), 7 * KIB, TTL);
        for _ in 0..3 {
            assert_eq!(*cache.get::<u64>("generation.catalog", "hot").unwrap(), 2);
        }
        cache.put("credential_mappings", "new", Arc::new(3u64), 8, TTL);
        assert!(cache.get::<u64>("generation.catalog", "hot").is_none());
        assert_eq!(
            *cache.get::<u64>("credential_mappings", "large").unwrap(),
            1
        );
        assert_eq!(*cache.get::<u64>("credential_mappings", "new").unwrap(), 3);
    }

    #[test]
    fn repeated_replacements_and_removals_preserve_values_under_pressure() {
        let cache = LocalCache::new(2 * KIB);
        cache.put("generation.catalog", "anchor", Arc::new(42u64), 8, TTL);
        for n in 0..200u64 {
            cache.put("generation.catalog", "a", Arc::new(n), 8, TTL);
            cache.put("generation.catalog", "a", Arc::new(n + 1), 8, TTL);
            assert_eq!(*cache.get::<u64>("generation.catalog", "a").unwrap(), n + 1);
            cache.remove("generation.catalog", "a");
            assert!(cache.get::<u64>("generation.catalog", "a").is_none());
            assert_eq!(
                *cache.get::<u64>("generation.catalog", "anchor").unwrap(),
                42
            );
        }
        cache.put("generation.catalog", "a", Arc::new(1u64), 8, TTL);
        cache.put("generation.catalog", "c", Arc::new(3u64), 8, TTL);
        assert_eq!(*cache.get::<u64>("generation.catalog", "c").unwrap(), 3);
        let retained = usize::from(cache.get::<u64>("generation.catalog", "anchor").is_some())
            + usize::from(cache.get::<u64>("generation.catalog", "a").is_some());
        assert_eq!(retained, 1);
        let ledger = cache.mutation.lock();
        assert_eq!(ledger.usage.iter().sum::<usize>(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn local_expiry_and_hash_collision_are_misses() {
        let cache = LocalCache::new(4 * KIB);
        let class = CacheClass::for_domain("generation.catalog").index();
        let hash = local_hash("generation.catalog", "requested");
        cache.put("generation.catalog", "requested", Arc::new(9u64), 8, TTL);
        // 只篡改完整身份，保留真实写入建立的哈希索引、队列与过期记录。
        let set_key = |key: &str| {
            let mut values = cache.values[class].write();
            Arc::get_mut(values.get_mut(&hash).unwrap()).unwrap().key = key.into();
        };
        set_key("collision");
        assert!(
            cache
                .get::<u64>("generation.catalog", "requested")
                .is_none()
        );
        cache.remove("generation.catalog", "requested");
        assert_eq!(
            cache.values[class].read().get(&hash).unwrap().key.as_ref(),
            "collision"
        );
        set_key("requested");
        tokio::time::advance(TTL).await;
        assert!(
            cache
                .get::<u64>("generation.catalog", "requested")
                .is_none()
        );
        cache.put("generation.catalog", "requested", Arc::new(10u64), 8, TTL);
        assert_eq!(
            *cache.get::<u64>("generation.catalog", "requested").unwrap(),
            10
        );
    }

    #[test]
    fn overwritten_and_evicted_values_drop_immediately_without_epoch_retention() {
        let cache = Arc::new(LocalCache::new(8 * KIB));
        let mut tracked_overwrites = Vec::new();
        for i in 0..80u64 {
            let payload = Arc::new(vec![i as u8; 1024]);
            let weak = Arc::downgrade(&payload);
            cache.put("affinity", "hot-key", payload, 1024, TTL);
            if let Some(prev) = tracked_overwrites.last() {
                assert!(
                    std::sync::Weak::upgrade(prev).is_none(),
                    "overwritten affinity entry #{i} must drop synchronously, not wait on crossbeam-epoch"
                );
            }
            tracked_overwrites.push(weak);
        }
        // Only the final version of hot-key should remain alive.
        let alive_overwrites = tracked_overwrites
            .iter()
            .filter(|w| w.upgrade().is_some())
            .count();
        assert_eq!(alive_overwrites, 1);

        let mut tracked_evictions = Vec::new();
        for i in 0..40u64 {
            let payload = Arc::new(vec![i as u8; 2048]);
            tracked_evictions.push(Arc::downgrade(&payload));
            cache.put(
                "generation.materialized",
                &format!("gen-{i}"),
                payload,
                2048,
                TTL,
            );
        }
        let alive_evictions = tracked_evictions
            .iter()
            .filter(|w| w.upgrade().is_some())
            .count();
        assert!(
            alive_evictions <= 4,
            "evicted materialized generations must drop synchronously within budget; alive={alive_evictions}"
        );
        let usage = cache.mutation.lock().domains["generation.materialized"].clone();
        assert!(
            usage.totals().1 <= 8 * KIB as u64,
            "retained resource lease bytes must not exceed cache capacity: {:?}",
            usage.totals()
        );
    }
}
