use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Mutex;

use crate::runtime_cache::RuntimeCache;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::{self, AiRequest};

/// 单个 `(principal, route_id)` 下记录的精确请求指纹上限。
const MAX_ENTRIES_PER_BUCKET: usize = 64;
/// 负向路由排除 TTL：15 分钟。
pub(crate) const VENDOR_REJECTION_TTL: Duration = Duration::from_secs(15 * 60);
const PUBLICATION_TIMEOUT: Duration = Duration::from_millis(100);
const CACHE_DOMAIN: &str = "vendor_rejection";

/// 按精确请求指纹记忆已被某类 Provider (`provider.vendor`) 拒收为非法请求的缓存。
///
/// 按 `(principal, route_id)` 分桶存储：从未触发过 vendor 非法请求的路由在读取时
/// 直接缓存 miss，避免在热路径上计算完整请求哈希。
#[derive(Clone)]
pub(crate) struct VendorRejectionCache {
    runtime_cache: RuntimeCache,
    mutation: Arc<Mutex<()>>,
    namespace: Arc<str>,
    ttl: Duration,
    max_entries: usize,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct VendorRejectionEntry {
    fingerprint: [u8; 32],
    vendors: BTreeSet<String>,
    expires_at_ms: u64,
}

#[derive(serde::Serialize)]
struct RequestFingerprintInput<'a> {
    controls: [u8; 32],
    continuation: Option<&'a stravia_runtime_contract::protocol::ir::Continuation>,
    item_hashes: Vec<[u8; 32]>,
}

impl VendorRejectionCache {
    pub(crate) fn new(runtime_cache: RuntimeCache) -> Self {
        crate::content_store::install_native_sha256();
        Self {
            runtime_cache,
            mutation: Arc::new(Mutex::new(())),
            namespace: uuid::Uuid::new_v4().to_string().into(),
            ttl: VENDOR_REJECTION_TTL,
            max_entries: MAX_ENTRIES_PER_BUCKET,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_ttl(runtime_cache: RuntimeCache, ttl: Duration) -> Self {
        Self {
            ttl,
            ..Self::new(runtime_cache)
        }
    }

    /// 返回当前请求在该 `(principal, route_id)` 下已被拒收的 `provider.vendor` 集合。
    pub(crate) async fn rejected_vendors(
        &self,
        principal: &Principal,
        route_id: &str,
        request: &AiRequest,
    ) -> HashSet<String> {
        let key = self.bucket_key(principal, route_id);
        let Some(entries) = self
            .runtime_cache
            .get::<VecDeque<VendorRejectionEntry>>(CACHE_DOMAIN, &key)
            .await
        else {
            return HashSet::new();
        };
        if entries.is_empty() {
            return HashSet::new();
        }
        let now_ms = unix_now_ms();
        let fingerprint = request_fingerprint(request);
        entries
            .iter()
            .find(|entry| entry.fingerprint == fingerprint && entry.expires_at_ms > now_ms)
            .map(|entry| entry.vendors.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 记录指定 `provider.vendor` 拒收了当前精确请求；同指纹多个 vendor 自动合并。
    pub(crate) async fn record_rejection(
        &self,
        principal: &Principal,
        route_id: &str,
        request: &AiRequest,
        vendor: &str,
    ) {
        let Some(vendor) = normalize_vendor(Some(vendor)) else {
            return;
        };
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        let key = self.bucket_key(principal, route_id);
        let fingerprint = request_fingerprint(request);
        let ttl_ms = self.ttl.as_millis().min(u64::MAX as u128) as u64;
        let publication = async {
            let _guard = self.mutation.lock().await;
            let now_ms = unix_now_ms();
            let expires_at_ms = now_ms.saturating_add(ttl_ms);
            let mut entries = self
                .runtime_cache
                .get::<VecDeque<VendorRejectionEntry>>(CACHE_DOMAIN, &key)
                .await
                .map(|existing| existing.as_ref().clone())
                .unwrap_or_default();
            entries.retain(|entry| entry.expires_at_ms > now_ms);
            if let Some(pos) = entries
                .iter()
                .position(|entry| entry.fingerprint == fingerprint)
            {
                let mut entry = entries.remove(pos).expect("position came from entries");
                entry.vendors.insert(vendor);
                entry.expires_at_ms = expires_at_ms;
                entries.push_back(entry);
            } else {
                while entries.len() >= self.max_entries {
                    entries.pop_front();
                }
                let mut vendors = BTreeSet::new();
                vendors.insert(vendor);
                entries.push_back(VendorRejectionEntry {
                    fingerprint,
                    vendors,
                    expires_at_ms,
                });
            }
            let estimated_bytes = std::mem::size_of::<VecDeque<VendorRejectionEntry>>()
                + entries.capacity() * std::mem::size_of::<VendorRejectionEntry>()
                + entries
                    .iter()
                    .map(|entry| {
                        entry
                            .vendors
                            .iter()
                            .map(|item| std::mem::size_of::<String>() + item.capacity())
                            .sum::<usize>()
                    })
                    .sum::<usize>();
            self.runtime_cache
                .put(
                    CACHE_DOMAIN,
                    &key,
                    Arc::new(entries),
                    estimated_bytes,
                    self.ttl,
                )
                .await;
        };
        if tokio::time::timeout(PUBLICATION_TIMEOUT, publication)
            .await
            .is_err()
        {
            tracing::warn!(
                "Vendor rejection cache publication timed out; negative route exclusion skipped"
            );
        }
    }

    fn bucket_key(&self, principal: &Principal, route_id: &str) -> String {
        let principal_key = principal.continuation_key();
        format!(
            "{}:{}:{principal_key}{route_id}",
            self.namespace,
            principal_key.len()
        )
    }
}

pub(crate) fn normalize_vendor(vendor: Option<&str>) -> Option<String> {
    vendor
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn request_fingerprint(request: &AiRequest) -> [u8; 32] {
    let input = RequestFingerprintInput {
        controls: ir::canonical::history_request_controls_hash(request),
        continuation: request.parameters.continuation.as_ref(),
        item_hashes: ir::canonical::item_hashes(&request.items),
    };
    let bytes = serde_json::to_vec(&input).expect("request fingerprint input must serialize");
    ir::canonical::hash_bytes(&bytes)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ir::{AiItem, Continuation, MessageContent, Role};

    fn text_request(items: &[&str]) -> AiRequest {
        AiRequest::new(
            "route-model",
            items
                .iter()
                .map(|item| AiItem {
                    role: Role::User,
                    content: MessageContent::Text(Arc::new((*item).into())),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                })
                .collect(),
        )
    }

    #[tokio::test]
    async fn exact_request_fingerprint_matches_only_identical_requests() {
        let cache = VendorRejectionCache::new(RuntimeCache::tinyufo(1024 * 1024));
        let owner = Principal::new("owner");
        let other_owner = Principal::new("other");
        let req = text_request(&["hello", "bad payload"]);

        cache
            .record_rejection(&owner, "route-1", &req, "antigravity")
            .await;

        assert_eq!(
            cache.rejected_vendors(&owner, "route-1", &req).await,
            HashSet::from(["antigravity".to_owned()])
        );
        // 不同消息、追加前缀、不同 principal、不同 route、不同 continuation 均不命中。
        assert!(
            cache
                .rejected_vendors(
                    &owner,
                    "route-1",
                    &text_request(&["hello", "bad payload", "more"])
                )
                .await
                .is_empty()
        );
        assert!(
            cache
                .rejected_vendors(&owner, "route-1", &text_request(&["hello"]))
                .await
                .is_empty()
        );
        assert!(
            cache
                .rejected_vendors(&other_owner, "route-1", &req)
                .await
                .is_empty()
        );
        assert!(
            cache
                .rejected_vendors(&owner, "route-2", &req)
                .await
                .is_empty()
        );

        let mut with_continuation = req.clone();
        with_continuation.parameters.continuation =
            Some(Continuation::PreviousResponse("resp_1".into()));
        assert!(
            cache
                .rejected_vendors(&owner, "route-1", &with_continuation)
                .await
                .is_empty()
        );

        let mut different_temp = req.clone();
        different_temp.generation.temperature = Some(0.3);
        assert!(
            cache
                .rejected_vendors(&owner, "route-1", &different_temp)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn merges_multiple_vendors_and_expires_after_ttl() {
        let cache = VendorRejectionCache::with_ttl(
            RuntimeCache::tinyufo(1024 * 1024),
            Duration::from_millis(40),
        );
        let owner = Principal::new("owner");
        let req = text_request(&["same"]);

        cache
            .record_rejection(&owner, "route-1", &req, "antigravity")
            .await;
        cache
            .record_rejection(&owner, "route-1", &req, "codex")
            .await;
        assert_eq!(
            cache.rejected_vendors(&owner, "route-1", &req).await,
            HashSet::from(["antigravity".to_owned(), "codex".to_owned()])
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            cache
                .rejected_vendors(&owner, "route-1", &req)
                .await
                .is_empty()
        );
    }
}
