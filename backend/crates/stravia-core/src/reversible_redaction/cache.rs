use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use stravia_credential_protection::store::{
    DetectedSecret, InternedMappings, Mapping, MappingSnapshot, MappingStore,
};
use stravia_runtime_contract::{Principal, redaction::RedactionError};
use tokio::sync::Mutex;

use crate::runtime_cache::RuntimeCache;

const MAPPINGS: &str = "credential_mappings";
const REFRESH_AFTER: Duration = Duration::from_secs(60);
const LOAD_SHARDS: usize = 32;
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

struct PresenceCache {
    generation: u64,
    expires_at: tokio::time::Instant,
    exists: bool,
}

/// 映射集合按主体共享动态预算，实例级存在标志只保留一份。
pub(super) struct CachedMappingStore {
    inner: Arc<dyn MappingStore>,
    cache: RuntimeCache,
    owner: u64,
    generation: AtomicU64,
    loads: [Mutex<()>; LOAD_SHARDS],
    presence: ArcSwap<Option<PresenceCache>>,
    presence_load: Mutex<()>,
}

// 刻意不实现 Debug，避免凭据原文进入诊断。owner 隔离替换适配器后的本地协调状态。
#[derive(Serialize, Deserialize)]
struct Cached<T> {
    owner: u64,
    generation: u64,
    value: T,
}

struct Mutation<'a> {
    generation: &'a AtomicU64,
    armed: bool,
}

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        if self.armed {
            // SQL 可能已经提交而确认尚未返回；取消不能让旧缓存继续有效。
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl CachedMappingStore {
    pub(super) fn new(inner: Arc<dyn MappingStore>, cache: RuntimeCache) -> Self {
        Self {
            inner,
            cache,
            owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
            generation: AtomicU64::new(0),
            loads: std::array::from_fn(|_| Mutex::new(())),
            presence: ArcSwap::default(),
            presence_load: Mutex::new(()),
        }
    }

    async fn cached<T: DeserializeOwned + Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
    ) -> Option<Arc<Cached<T>>> {
        let generation = self.generation.load(Ordering::Acquire);
        let entry = self.cache.get::<Cached<T>>(domain, key).await?;
        (entry.owner == self.owner
            && entry.generation == generation
            && self.generation.load(Ordering::Acquire) == generation)
            .then_some(entry)
    }

    fn cached_presence(&self) -> Option<bool> {
        let current = self.presence.load();
        let entry = current.as_ref().as_ref()?;
        (entry.generation == self.generation.load(Ordering::Acquire)
            && tokio::time::Instant::now() < entry.expires_at)
            .then_some(entry.exists)
    }

    fn load_shard(&self, principal: &str) -> &Mutex<()> {
        let mut hash = DefaultHasher::new();
        principal.hash(&mut hash);
        &self.loads[hash.finish() as usize % LOAD_SHARDS]
    }

    async fn remember<T: Serialize + Send + Sync + 'static>(
        &self,
        domain: &'static str,
        key: &str,
        value: T,
        estimated_bytes: usize,
        started: Instant,
        generation: u64,
    ) {
        if self.generation.load(Ordering::Acquire) != generation
            || !self
                .cache
                .can_admit::<Cached<T>>(domain, key, estimated_bytes)
        {
            return;
        }
        self.cache
            .put(
                domain,
                key,
                Arc::new(Cached {
                    owner: self.owner,
                    generation,
                    value,
                }),
                estimated_bytes,
                REFRESH_AFTER.saturating_sub(started.elapsed()),
            )
            .await;
        // Redis 写入可与失效并发；值内的代次让迟到写入只能导致 miss，不能复活旧快照。
    }
}

fn snapshot_weight(mappings: &Vec<Mapping>) -> usize {
    let mut bytes = std::mem::size_of::<Cached<MappingSnapshot>>()
        .saturating_add(std::mem::size_of::<Vec<Mapping>>())
        .saturating_add(
            mappings
                .capacity()
                .saturating_mul(std::mem::size_of::<Mapping>()),
        );
    for mapping in mappings {
        bytes = bytes
            .saturating_add(mapping.reference.capacity())
            .saturating_add(mapping.secret.capacity())
            .saturating_add(std::mem::size_of_val(mapping.rule_ids.as_slice()));
        for rule in mapping.rule_ids.as_slice() {
            bytes = bytes.saturating_add(rule.capacity());
        }
    }
    bytes
}

#[async_trait]
impl MappingStore for CachedMappingStore {
    async fn active(&self, principal: &Principal) -> Result<MappingSnapshot, RedactionError> {
        let key = principal.continuation_key();
        let key = key.as_str();
        if let Some(entry) = self.cached::<MappingSnapshot>(MAPPINGS, key).await {
            return Ok(Arc::clone(&entry.value));
        }
        let _load = self.load_shard(key).lock().await;
        if let Some(entry) = self.cached::<MappingSnapshot>(MAPPINGS, key).await {
            return Ok(Arc::clone(&entry.value));
        }
        let started = Instant::now();
        let generation = self.generation.load(Ordering::Acquire);
        let mappings = self.inner.active(principal).await?;
        self.remember(
            MAPPINGS,
            key,
            Arc::clone(&mappings),
            snapshot_weight(&mappings),
            started,
            generation,
        )
        .await;
        Ok(mappings)
    }

    async fn any_active(&self) -> Result<bool, RedactionError> {
        if let Some(exists) = self.cached_presence() {
            return Ok(exists);
        }
        let _load = self.presence_load.lock().await;
        if let Some(exists) = self.cached_presence() {
            return Ok(exists);
        }
        let expires_at = tokio::time::Instant::now() + REFRESH_AFTER;
        let generation = self.generation.load(Ordering::Acquire);
        let exists = self.inner.any_active().await?;
        self.presence.store(Arc::new(Some(PresenceCache {
            generation,
            expires_at,
            exists,
        })));
        Ok(exists)
    }

    async fn intern(
        &self,
        principal: &Principal,
        secrets: &[DetectedSecret],
    ) -> Result<InternedMappings, RedactionError> {
        if secrets.is_empty() {
            return self.inner.intern(principal, secrets).await;
        }
        let mut mutation = Mutation {
            generation: &self.generation,
            armed: true,
        };
        let result = self.inner.intern(principal, secrets).await;
        if let Ok(interned) = &result {
            // 快照携带检出时间，决定替换资格；新建或推进后旧快照会让刚被检出的秘密在
            // 缓存期内仍按旧时间判断。推进每个映射每小时最多一次，不会抵消跨请求缓存。
            if !interned.created.is_empty() || interned.renewed {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            mutation.armed = false;
        }
        result
    }

    async fn publish(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<(), RedactionError> {
        self.inner.publish(principal, references).await
    }

    async fn sweep(&self, now: i64, retention: Duration) -> Result<u64, RedactionError> {
        let mut mutation = Mutation {
            generation: &self.generation,
            armed: true,
        };
        let result = self.inner.sweep(now, retention).await;
        if let Ok(removed) = &result {
            if *removed != 0 {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            mutation.armed = false;
        }
        result
    }

    async fn plaintext(&self, reference: &str) -> Result<Option<String>, RedactionError> {
        self.inner.plaintext(reference).await
    }
}
