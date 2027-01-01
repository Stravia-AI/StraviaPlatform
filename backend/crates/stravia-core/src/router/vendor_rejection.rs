use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Mutex;

use crate::runtime_cache::RuntimeCache;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::{self, CanonicalPrefixView};

/// 单个 `(principal, route_id)` 下记录的精确请求指纹上限。
const MAX_ENTRIES_PER_BUCKET: usize = 64;
/// 负向路由排除 TTL：15 分钟。
pub(crate) const VENDOR_REJECTION_TTL: Duration = Duration::from_secs(15 * 60);
const PUBLICATION_TIMEOUT: Duration = Duration::from_millis(100);
const CACHE_DOMAIN: &str = "vendor_rejection";

/// 按精确请求指纹记忆供应商非法请求和内容策略拒绝。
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
    scope: RejectionScope,
    expires_at_ms: u64,
}

/// 供应商参数限制只排除同类目标；内容策略拒绝对整个请求生效。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum RejectionScope {
    Vendors(HashSet<String>),
    ContentFiltered,
}

#[derive(serde::Serialize)]
struct RequestFingerprintInput<'a> {
    controls: [u8; 32],
    continuation: Option<&'a stravia_runtime_contract::protocol::ir::Continuation>,
    item_hashes: &'a [[u8; 32]],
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

    /// 返回精确请求仍有效的拒绝范围；未命中分桶时不计算请求哈希。
    pub(crate) async fn lookup(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) -> Option<RejectionScope> {
        let key = self.bucket_key(principal, route_id);
        let entries = self
            .runtime_cache
            .get::<VecDeque<VendorRejectionEntry>>(CACHE_DOMAIN, &key)
            .await?;
        let now_ms = unix_now_ms();
        let fingerprint = request_fingerprint(prefix);
        entries
            .iter()
            .find(|entry| entry.fingerprint == fingerprint && entry.expires_at_ms > now_ms)
            .map(|entry| entry.scope.clone())
    }

    /// 记录指定 `provider.vendor` 拒收了当前精确请求；同指纹多个 vendor 自动合并。
    pub(crate) async fn record_rejection(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
        vendor: &str,
    ) {
        let Some(vendor) = normalize_vendor(Some(vendor)) else {
            return;
        };
        self.record(
            principal,
            route_id,
            prefix,
            RejectionScope::Vendors(HashSet::from([vendor])),
        )
        .await;
    }

    /// 合并同一精确请求的拒绝范围，内容策略拒绝不被并发的供应商拒绝降级。
    pub(crate) async fn record(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
        mut scope: RejectionScope,
    ) {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return;
        }
        let key = self.bucket_key(principal, route_id);
        let fingerprint = request_fingerprint(prefix);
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
                let entry = entries.remove(pos).expect("position came from entries");
                match (entry.scope, &mut scope) {
                    (RejectionScope::Vendors(existing), RejectionScope::Vendors(vendors)) => {
                        vendors.extend(existing);
                    }
                    _ => scope = RejectionScope::ContentFiltered,
                }
            }
            while entries.len() >= self.max_entries {
                entries.pop_front();
            }
            entries.push_back(VendorRejectionEntry {
                fingerprint,
                scope,
                expires_at_ms,
            });
            let estimated_bytes = std::mem::size_of::<VecDeque<VendorRejectionEntry>>()
                + entries.capacity() * std::mem::size_of::<VendorRejectionEntry>()
                + entries
                    .iter()
                    .map(|entry| match &entry.scope {
                        RejectionScope::ContentFiltered => 0,
                        RejectionScope::Vendors(vendors) => {
                            vendors.capacity() * std::mem::size_of::<String>()
                                + vendors.iter().map(String::capacity).sum::<usize>()
                        }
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

fn request_fingerprint(prefix: &CanonicalPrefixView) -> [u8; 32] {
    let input = RequestFingerprintInput {
        controls: if prefix.request().meta.system_blocks.is_empty() {
            prefix.history_controls_hash()
        } else {
            ir::canonical::provider_request_controls_hash(prefix.request())
        },
        continuation: prefix.request().parameters.continuation.as_ref(),
        item_hashes: prefix.item_hashes(),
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
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiRequest, Continuation, MessageContent, Role,
    };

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

    fn prefix(request: &AiRequest) -> CanonicalPrefixView {
        CanonicalPrefixView::from_request(request.clone())
    }

    #[tokio::test]
    async fn exact_request_fingerprint_matches_only_identical_requests() {
        let cache = VendorRejectionCache::new(RuntimeCache::local(1024 * 1024));
        let owner = Principal::new("owner");
        let other_owner = Principal::new("other");
        let req = text_request(&["hello", "bad payload"]);
        let req_prefix = prefix(&req);

        cache
            .record_rejection(&owner, "route-1", &req_prefix, "antigravity")
            .await;

        assert_eq!(
            cache.lookup(&owner, "route-1", &req_prefix).await,
            Some(RejectionScope::Vendors(HashSet::from([
                "antigravity".to_owned()
            ])))
        );
        // 不同消息、追加前缀、不同 principal、不同 route、不同 continuation 均不命中。
        assert!(
            cache
                .lookup(
                    &owner,
                    "route-1",
                    &prefix(&text_request(&["hello", "bad payload", "more"]))
                )
                .await
                .is_none()
        );
        assert!(
            cache
                .lookup(&owner, "route-1", &prefix(&text_request(&["hello"])))
                .await
                .is_none()
        );
        assert!(
            cache
                .lookup(&other_owner, "route-1", &req_prefix)
                .await
                .is_none()
        );
        assert!(cache.lookup(&owner, "route-2", &req_prefix).await.is_none());

        let mut with_continuation = req.clone();
        with_continuation.parameters.continuation =
            Some(Continuation::PreviousResponse("resp_1".into()));
        assert!(
            cache
                .lookup(&owner, "route-1", &prefix(&with_continuation))
                .await
                .is_none()
        );

        let mut different_temp = req.clone();
        different_temp.generation.temperature = Some(0.3);
        assert!(
            cache
                .lookup(&owner, "route-1", &prefix(&different_temp))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn content_filter_takes_precedence_over_vendor_exclusions_in_either_order() {
        let cache = VendorRejectionCache::new(RuntimeCache::local(1024 * 1024));
        let owner = Principal::new("owner");
        let request = prefix(&text_request(&["blocked"]));
        cache
            .record_rejection(&owner, "route", &request, "first")
            .await;
        cache
            .record(&owner, "route", &request, RejectionScope::ContentFiltered)
            .await;
        cache
            .record_rejection(&owner, "route", &request, "second")
            .await;
        assert_eq!(
            cache.lookup(&owner, "route", &request).await,
            Some(RejectionScope::ContentFiltered)
        );
    }

    #[tokio::test]
    async fn merges_multiple_vendors_and_expires_after_ttl() {
        let cache = VendorRejectionCache::with_ttl(
            RuntimeCache::local(1024 * 1024),
            Duration::from_millis(40),
        );
        let owner = Principal::new("owner");
        let req = prefix(&text_request(&["same"]));

        cache
            .record_rejection(&owner, "route-1", &req, "antigravity")
            .await;
        cache
            .record_rejection(&owner, "route-1", &req, "codex")
            .await;
        assert_eq!(
            cache.lookup(&owner, "route-1", &req).await,
            Some(RejectionScope::Vendors(HashSet::from([
                "antigravity".to_owned(),
                "codex".to_owned()
            ])))
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(cache.lookup(&owner, "route-1", &req).await.is_none());
    }

    #[tokio::test]
    async fn lookup_miss_keeps_prefix_view_lazy_and_hit_reuses_cached_hashes() {
        let cache = VendorRejectionCache::new(RuntimeCache::local(1024 * 1024));
        let owner = Principal::new("owner");
        let req = Arc::new(text_request(&["alpha", "beta"]));
        let view = CanonicalPrefixView::new(Arc::clone(&req));

        // 未命中分桶时不应触发 item_hashes 懒计算。
        assert!(cache.lookup(&owner, "route-miss", &view).await.is_none());
        let debug_before = format!("{view:?}");
        assert!(debug_before.contains("item_index_ready: false"));

        cache
            .record_rejection(&owner, "route-hit", &view, "codex")
            .await;
        let hashes_arc = view.item_hashes_arc();
        assert_eq!(
            cache.lookup(&owner, "route-hit", &view).await,
            Some(RejectionScope::Vendors(HashSet::from(["codex".to_owned()])))
        );
        assert!(Arc::ptr_eq(&hashes_arc, &view.item_hashes_arc()));
    }
}
