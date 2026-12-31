mod materializations;

use super::*;
use std::collections::HashSet;

pub(super) const DISCOVERY_WORKSPACE_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct DecodedDiscoveryNode {
    pub(super) id: TurnNodeId,
    pub(super) parent_id: Option<TurnNodeId>,
    pub(super) persisted: PersistedResponseNode<'static>,
}

/// Request-local storage reads and domain decoding share one logical budget.
/// Cached entries are immutable deltas, never accumulated history prefixes.
pub(super) struct DiscoveryWorkspace {
    context: Option<stravia_runtime_contract::turn_chain::TurnReadContext>,
    client_context: Option<stravia_runtime_contract::turn_chain::TurnReadContext>,
    budget: usize,
    last_hash_cache: Option<DiscoveryHashCache>,
}

/// Request-local reuse for preparation and attribution; consumers cannot inspect nodes.
pub(crate) struct GenerationDiscoveryWorkspace(DiscoveryWorkspace);

impl GenerationDiscoveryWorkspace {
    pub(crate) fn new(principal: &Principal) -> Self {
        Self(DiscoveryWorkspace::new(principal, true))
    }

    pub(super) fn workspace(&mut self) -> &mut DiscoveryWorkspace {
        &mut self.0
    }
}

impl DiscoveryWorkspace {
    pub(super) fn new(principal: &Principal, enabled: bool) -> Self {
        Self {
            context: enabled.then(|| {
                stravia_runtime_contract::turn_chain::TurnReadContext::new(
                    principal,
                    TurnNodeKind::Response,
                )
                .with_decoder(Self::decode_shared_node)
            }),
            client_context: None,
            budget: DISCOVERY_WORKSPACE_BYTES,
            last_hash_cache: None,
        }
    }

    pub(super) fn clone_hash_cache_for(
        &self,
        request: &Arc<AiRequest>,
    ) -> Option<DiscoveryHashCache> {
        self.last_hash_cache
            .as_ref()
            .filter(|cache| cache.matches_request(request))
            .cloned()
    }

    /// 释放指向指定临时快照的哈希缓存强引用，避免后续 `Arc::unwrap_or_clone` 退化为深拷贝。
    pub(super) fn clear_hash_cache_for(&mut self, request: &Arc<AiRequest>) {
        if self
            .last_hash_cache
            .as_ref()
            .is_some_and(|cache| cache.matches_request(request))
        {
            self.last_hash_cache = None;
        }
    }

    pub(super) fn into_request(self) -> Option<GenerationDiscoveryWorkspace> {
        let has_full = self
            .context
            .as_ref()
            .is_some_and(|context| !context.is_empty());
        let has_client = self
            .client_context
            .as_ref()
            .is_some_and(|context| !context.is_empty());
        let has_hash_cache = self.last_hash_cache.is_some();
        (has_full || has_client || has_hash_cache).then_some(GenerationDiscoveryWorkspace(self))
    }

    fn enable(&mut self, principal: &Principal) {
        if self.context.is_none() {
            self.context = Some(
                stravia_runtime_contract::turn_chain::TurnReadContext::with_budget(
                    principal,
                    TurnNodeKind::Response,
                    self.budget,
                )
                .with_decoder(Self::decode_shared_node),
            );
        }
    }

    fn enable_client(&mut self, principal: &Principal) {
        if self.budget == 0 {
            return;
        }
        if !self
            .client_context
            .as_ref()
            .is_some_and(|context| context.matches(principal, TurnNodeKind::Response))
        {
            self.client_context = Some(
                stravia_runtime_contract::turn_chain::TurnReadContext::with_budget(
                    principal,
                    TurnNodeKind::Response,
                    self.budget,
                )
                .with_decoder(Self::decode_shared_client_node),
            );
        }
    }

    fn is_enabled_for(&self, principal: &Principal) -> bool {
        self.budget > 0
            && self
                .context
                .as_ref()
                .is_some_and(|context| context.matches(principal, TurnNodeKind::Response))
    }

    #[cfg(test)]
    pub(super) fn with_budget(principal: &Principal, budget: usize) -> Self {
        Self {
            context: Some(
                stravia_runtime_contract::turn_chain::TurnReadContext::with_budget(
                    principal,
                    TurnNodeKind::Response,
                    budget,
                )
                .with_decoder(Self::decode_shared_node),
            ),
            client_context: None,
            budget,
            last_hash_cache: None,
        }
    }

    pub(super) fn chain(
        &mut self,
        principal: &Principal,
        id: &TurnNodeId,
        now: std::time::Instant,
    ) -> Option<(Vec<Arc<DecodedDiscoveryNode>>, std::time::Instant)> {
        if !self.is_enabled_for(principal) {
            return None;
        }
        let chain = self.context.as_ref()?.get(id)?;
        if chain.expires_at <= now {
            return None;
        }
        let nodes = chain
            .nodes
            .into_iter()
            .map(|node| node.decoded?.downcast::<DecodedDiscoveryNode>().ok())
            .collect::<Option<Vec<_>>>()?;
        Some((nodes, chain.expires_at))
    }

    #[cfg(test)]
    pub(super) fn decode_chain(
        &mut self,
        _principal: &Principal,
        nodes: Vec<stravia_runtime_contract::turn_chain::TurnNode>,
    ) -> Result<Vec<Arc<DecodedDiscoveryNode>>, String> {
        nodes.into_iter().map(Self::decode_node).collect()
    }

    fn decode_shared_node(
        node: stravia_runtime_contract::turn_chain::TurnNode,
    ) -> Result<Arc<dyn std::any::Any + Send + Sync>, String> {
        Self::decode_node(node).map(|node| node as Arc<dyn std::any::Any + Send + Sync>)
    }

    fn decode_shared_client_node(
        node: stravia_runtime_contract::turn_chain::TurnNode,
    ) -> Result<Arc<dyn std::any::Any + Send + Sync>, String> {
        decode_client_node(node).map(|node| Arc::new(node) as Arc<dyn std::any::Any + Send + Sync>)
    }

    fn decode_node(
        mut node: stravia_runtime_contract::turn_chain::TurnNode,
    ) -> Result<Arc<DecodedDiscoveryNode>, String> {
        let parent_id = node.parent_id.take();
        let (id, persisted) = decode_response_node(node)?;
        Ok(Arc::new(DecodedDiscoveryNode {
            id,
            parent_id,
            persisted,
        }))
    }

    async fn read_client_nodes(
        &mut self,
        store: &crate::turn_chain::SqlTurnChainStore,
        principal: &Principal,
        id: &TurnNodeId,
        cached_parent: impl FnOnce(&TurnNodeId) -> Option<Arc<MaterializedGeneration>>,
    ) -> Result<Vec<Arc<DecodedClientNode>>, TurnUnavailable> {
        use tracing::Instrument as _;
        self.enable_client(principal);
        let Some(context) = self.client_context.as_mut() else {
            let chain = store
                .materialize_with_expiry_filtered(
                    principal,
                    TurnNodeKind::Response,
                    id,
                    Some(prefix_rebuild_slot_filter),
                )
                .await?;
            return chain
                .nodes
                .into_iter()
                .map(|node| {
                    decode_client_node(node)
                        .map(Arc::new)
                        .map_err(TurnUnavailable::Decode)
                })
                .collect();
        };
        let span = tracing::info_span!(
            target: "stravia::perf",
            "generation_chain.client_history.load",
            status = tracing::field::Empty
        );
        let chain = store
            .materialize_in_context_filtered(
                principal,
                TurnNodeKind::Response,
                id,
                context,
                prefix_rebuild_slot_filter,
                |id| cached_parent(id).filter(|value| value.client_ranges.is_some()),
            )
            .instrument(span.clone())
            .await;
        span.record("status", if chain.is_ok() { "completed" } else { "error" });
        let (mut chain, parent) = chain.inspect_err(|_| {
            context.begin_read();
        })?;
        let mut nodes = Vec::with_capacity(chain.nodes.len());
        if let Some(prefix) = &parent {
            let mut start = 0;
            for (id, input, end) in prefix.client_ranges.iter().flatten() {
                nodes.push(Arc::new(DecodedClientNode {
                    id: TurnNodeId::new(id),
                    replace: false,
                    input: prefix.client_items[start..*input].to_vec(),
                    output: prefix.client_items[*input..*end].to_vec(),
                }));
                start = *end;
            }
        }
        for node in &mut chain.nodes {
            let decoded = if let Some(decoded) = node.decoded.as_ref() {
                Arc::clone(decoded)
                    .downcast::<DecodedClientNode>()
                    .map_err(|_| {
                        context.begin_read();
                        TurnUnavailable::Decode("invalid client history decode".into())
                    })?
            } else {
                let raw = node.raw.take().ok_or_else(|| {
                    context.begin_read();
                    TurnUnavailable::Decode("missing client history payload".into())
                })?;
                Arc::new(
                    decode_client_node(Arc::try_unwrap(raw).unwrap_or_else(|raw| (*raw).clone()))
                        .map_err(|error| {
                        context.begin_read();
                        TurnUnavailable::Decode(error)
                    })?,
                )
            };
            nodes.push(decoded);
        }
        if parent.is_none() && context.admission_open() {
            let decoded = nodes
                .iter()
                .map(|node| {
                    let size = if context.retains_node(&node.id) {
                        0
                    } else {
                        client_node_retained_bytes(node)
                    };
                    (
                        Arc::clone(node) as Arc<dyn std::any::Any + Send + Sync>,
                        size,
                    )
                })
                .collect();
            context.admit(&chain, decoded);
        }
        Ok(nodes)
    }

    pub(super) async fn visit_client_items_filtered(
        &mut self,
        store: &crate::turn_chain::SqlTurnChainStore,
        principal: &Principal,
        id: &TurnNodeId,
        cached_parent: impl FnOnce(&TurnNodeId) -> Option<Arc<MaterializedGeneration>>,
        visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize),
    ) -> anyhow::Result<bool> {
        if let Some((nodes, _)) = self.chain(principal, id, std::time::Instant::now()) {
            tracing::Span::current().record("node_count", nodes.len() as u64);
            visit_client_items_from_nodes(&nodes, visit);
            return Ok(true);
        }
        let nodes = match self
            .read_client_nodes(store, principal, id, cached_parent)
            .await
        {
            Ok(nodes) => nodes,
            Err(TurnUnavailable::Unavailable) => return Ok(false),
            Err(error) => return Err(anyhow::Error::new(error)),
        };
        tracing::Span::current().record("node_count", nodes.len() as u64);
        visit_client_items_from_client_nodes(&nodes, visit);
        Ok(true)
    }

    async fn read(
        &mut self,
        store: &dyn TurnChainStore,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<
        (
            Vec<Arc<DecodedDiscoveryNode>>,
            stravia_runtime_contract::turn_chain::SharedMaterializedTurnChain,
        ),
        TurnUnavailable,
    > {
        use tracing::Instrument as _;
        let context = self.context.as_mut().ok_or(TurnUnavailable::Unavailable)?;
        let span = tracing::info_span!(target: "stravia::perf", "generation_chain.history.load", status = tracing::field::Empty);
        let chain = store
            .materialize_in_context(principal, TurnNodeKind::Response, id, context)
            .instrument(span.clone())
            .await;
        span.record("status", if chain.is_ok() { "completed" } else { "error" });
        let mut chain = chain.inspect_err(|_| {
            context.begin_read();
        })?;
        let mut nodes = Vec::with_capacity(chain.nodes.len());
        for node in &mut chain.nodes {
            let decoded = if let Some(decoded) = node.decoded.as_ref() {
                Arc::clone(decoded)
                    .downcast::<DecodedDiscoveryNode>()
                    .map_err(|_| {
                        context.begin_read();
                        TurnUnavailable::Decode("invalid request history decode".into())
                    })?
            } else {
                let raw = node.raw.take().ok_or_else(|| {
                    context.begin_read();
                    TurnUnavailable::Decode("missing request history payload".into())
                })?;
                Self::decode_node(Arc::try_unwrap(raw).unwrap_or_else(|raw| (*raw).clone()))
                    .map_err(|error| {
                        context.begin_read();
                        TurnUnavailable::Decode(error)
                    })?
            };
            nodes.push(decoded);
        }
        Ok((nodes, chain))
    }

    pub(super) async fn visit_client_items(
        &mut self,
        store: &dyn TurnChainStore,
        principal: &Principal,
        id: &TurnNodeId,
        visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize),
    ) -> anyhow::Result<bool> {
        let (nodes, chain) = match self.read(store, principal, id).await {
            Ok(read) => read,
            Err(TurnUnavailable::Unavailable) => return Ok(false),
            Err(error) => return Err(anyhow::Error::new(error)),
        };
        tracing::Span::current().record("node_count", nodes.len() as u64);
        visit_client_items_from_nodes(&nodes, visit);
        self.retain(principal, &nodes, &chain);
        Ok(true)
    }

    fn fold(
        &mut self,
        principal: &Principal,
        nodes: &[Arc<DecodedDiscoveryNode>],
        chain: &stravia_runtime_contract::turn_chain::SharedMaterializedTurnChain,
        retention_days: u32,
    ) -> Result<MaterializedGeneration, String> {
        match materialize_discovery_nodes(nodes, chain.expires_at, retention_days) {
            Ok(materialized) => {
                self.retain(principal, nodes, chain);
                Ok(materialized)
            }
            Err(error) => {
                if let Some(context) = self.context.as_mut() {
                    context.begin_read();
                }
                Err(error)
            }
        }
    }

    fn retain(
        &mut self,
        principal: &Principal,
        nodes: &[Arc<DecodedDiscoveryNode>],
        chain: &stravia_runtime_contract::turn_chain::SharedMaterializedTurnChain,
    ) {
        if !self.is_enabled_for(principal)
            || !self
                .context
                .as_ref()
                .is_some_and(|context| context.admission_open())
        {
            return;
        }
        let context = self.context.as_ref().expect("enabled request context");
        let decoded = nodes
            .iter()
            .map(|node| {
                let size = if context.retains_node(&node.id) {
                    0
                } else {
                    persisted_node_retained_bytes(&node.persisted)
                        .saturating_add(node.id.as_str().len())
                        .saturating_add(node.parent_id.as_ref().map_or(0, |id| id.as_str().len()))
                        .saturating_add(128)
                };
                (
                    Arc::clone(node) as Arc<dyn std::any::Any + Send + Sync>,
                    size,
                )
            })
            .collect();
        self.context
            .as_mut()
            .expect("enabled request context")
            .admit(chain, decoded);
    }
}

#[derive(Clone)]
pub(super) struct GenerationChainStore {
    pub(super) turn_chain: Arc<dyn TurnChainStore>,
    sql_turn_chain: Option<Arc<crate::turn_chain::SqlTurnChainStore>>,
    /// 与 Turn Chain 共享的内存保留天数；缓存命中时按当前值重算有效期。
    pub(super) retention: crate::history_retention::HistoryRetention,
    runtime_cache: RuntimeCache,
    flights: materializations::Materializations,
}

#[derive(Serialize, Deserialize)]
pub(super) struct MaterializedGeneration {
    pub(super) root_id: String,
    pub(super) compaction_record_ids: Vec<String>,
    pub(super) effective_items: Arc<Vec<FrozenItem>>,
    pub(super) processed_input_items: usize,
    pub(super) client_items: Arc<Vec<FrozenItem>>,
    /// 两个不可变窗口的完整逻辑权重，父键退休后子键仍承担整个前缀。
    #[serde(skip)]
    pub(super) window_bytes: std::sync::OnceLock<usize>,
    pub(super) effective_request: Option<Arc<EffectiveRequestConfig>>,
    #[serde(skip)]
    pub(super) memo: Arc<crate::turn_chain::content::ScalarMemo>,
    /// 仅在全部祖先都是当前 client_items 的前缀时可用；Replace 必须回放旧窗口。
    #[serde(skip)]
    pub(super) client_ranges: Option<Vec<(String, usize, usize)>>,
    pub(super) effective_system: Option<String>,
    pub(super) upstream_response_id: Option<String>,
    pub(super) effective_state: GenerationChainState,
    pub(super) media_turn_messages: Vec<(usize, Vec<String>)>,
    pub(super) client_history: Option<ClientHistoryState>,
    /// `history_unit_count(client_items)`，物化时与 context fingerprint 同遍算出，
    /// 供候选匹配直接引用，避免每次命中前重复投影整段历史。
    pub(super) client_item_units: usize,
    /// 末尾节点 `client_output` 在 `client_items` 尾部的条数，供重启后
    /// `SoftLineageIndex` 冷重建精确切分输入与已交付输出。
    #[serde(default)]
    pub(super) last_client_output_len: usize,
    /// 严格短于当前头节点 `client_items.len()` 的祖先节点 ID；
    /// 当 `compaction_source` 命中头节点缓存且匹配成功时，可直接跳过这些不可能胜出或触发冲突的祖先。
    #[serde(default)]
    pub(super) shorter_ancestor_ids: Vec<String>,
    pub(super) payload_version: u32,
    #[serde(with = "cache_deadline")]
    pub(super) expires_at: std::time::Instant,
    /// 物化时的保留天数；命中时按当前天数平移有效期。
    pub(super) retention_days: u32,
}

impl MaterializedGeneration {
    pub(super) fn client_context(&self) -> Option<([u8; 32], usize)> {
        let history = self.client_history.as_ref()?;
        Some((
            context_hash_from_hex(&history.context_fingerprint)?,
            self.client_item_units,
        ))
    }
    /// Logical retained size for cache admission: shared item windows are
    /// charged once per distinct allocation plus their handle storage. Metadata
    /// strings and request controls (including JSON schemas and native tools)
    /// are added directly; this is not a serialized length.
    fn retained_bytes(&self) -> usize {
        let Self {
            root_id,
            compaction_record_ids,
            effective_items,
            window_bytes,
            memo,
            client_ranges,
            processed_input_items: _,
            client_items,
            effective_request,
            effective_system,
            upstream_response_id,
            effective_state,
            media_turn_messages,
            client_history,
            client_item_units: _,
            last_client_output_len: _,
            shorter_ancestor_ids,
            payload_version: _,
            expires_at: _,
            retention_days: _,
        } = self;
        let mut bytes = std::mem::size_of::<Self>()
            .saturating_add(*window_bytes.get_or_init(|| {
                shared_window_bytes(&[effective_items.as_slice(), client_items.as_slice()])
            }))
            .saturating_add(4 * std::mem::size_of::<usize>())
            .saturating_add(root_id.capacity())
            .saturating_add(upstream_response_id.as_ref().map_or(0, String::capacity))
            .saturating_add(effective_system.as_ref().map_or(0, String::capacity))
            .saturating_add(
                effective_request
                    .as_deref()
                    .map_or(0, EffectiveRequestConfig::retained_bytes),
            )
            .saturating_add(effective_state.heap_bytes())
            .saturating_add(string_vec_bytes(compaction_record_ids))
            .saturating_add(string_vec_bytes(shorter_ancestor_ids))
            .saturating_add(std::mem::size_of_val(media_turn_messages.as_slice()));
        bytes = bytes.saturating_add(memo.retained_bytes());
        if let Some(ranges) = client_ranges {
            bytes = bytes.saturating_add(std::mem::size_of_val(ranges.as_slice()));
            for (id, _, _) in ranges {
                bytes = bytes.saturating_add(id.capacity());
            }
        }
        for (_, turn_ids) in media_turn_messages {
            bytes = bytes.saturating_add(string_vec_bytes(turn_ids));
        }
        if let Some(history) = client_history {
            bytes = bytes.saturating_add(history.heap_bytes());
        }
        bytes
    }
}

/// 流式规范单元前缀比对器：沿祖先链 root→head 边折叠客户端历史边与 `request.items` 逐项比对，
/// 零 SHA-256、零整段复检；1-to-1 同构项走借用零拷贝快路径，多单元拆分/零单元项回退到规范单元队列，
/// 语义与 `history_item_refs_equal(client_items, &request[..count])` 严格等价。
pub(super) struct StreamingPrefixMatcher<'a> {
    request: &'a [AiItem],
    req_idx: usize,
    req_units: std::collections::VecDeque<serde_json::Value>,
    still_matching: bool,
}

impl<'a> StreamingPrefixMatcher<'a> {
    pub(super) fn new(request: &'a [AiItem]) -> Self {
        Self {
            request,
            req_idx: 0,
            req_units: std::collections::VecDeque::new(),
            still_matching: true,
        }
    }

    fn reset(&mut self) {
        self.req_idx = 0;
        self.req_units.clear();
        self.still_matching = true;
    }

    /// 已推入的历史在请求中的结束位置；出现差异或停在某一项中间时没有位置。
    pub(super) fn boundary(&self) -> Option<usize> {
        (self.still_matching && self.req_units.is_empty()).then_some(self.req_idx)
    }

    pub(super) fn push(&mut self, item: &AiItem) {
        if !self.still_matching {
            return;
        }
        // 快路径：绝大多数历史条目与请求条目一一对应，直接用借用视图比对，避免克隆大文本。
        if self.req_units.is_empty()
            && self.req_idx < self.request.len()
            && stravia_runtime_contract::protocol::ir::canonical::history_item_refs_equal(
                std::iter::once(item),
                std::iter::once(&self.request[self.req_idx]),
            )
        {
            self.req_idx += 1;
            return;
        }
        for unit in stravia_runtime_contract::protocol::ir::canonical::history_item_values(item) {
            while self.req_units.is_empty() {
                if self.req_idx >= self.request.len() {
                    self.still_matching = false;
                    return;
                }
                let next = stravia_runtime_contract::protocol::ir::canonical::history_item_values(
                    &self.request[self.req_idx],
                );
                self.req_idx += 1;
                self.req_units.extend(next);
            }
            if self.req_units.front() != Some(&unit) {
                self.still_matching = false;
                return;
            }
            self.req_units.pop_front();
        }
    }

    fn matches_prefix(&mut self, count: usize) -> bool {
        if !self.still_matching || count > self.request.len() || !self.req_units.is_empty() {
            return false;
        }
        while self.req_idx < count {
            let next = stravia_runtime_contract::protocol::ir::canonical::history_item_values(
                &self.request[self.req_idx],
            );
            self.req_idx += 1;
            if !next.is_empty() {
                self.req_units.extend(next);
                return false;
            }
        }
        self.req_idx == count && self.req_units.is_empty()
    }
}

#[derive(Serialize, Deserialize)]
struct CachedCatalog {
    catalog: Result<Arc<Vec<FrozenItem>>, String>,
    #[serde(with = "cache_deadline")]
    expires_at: std::time::Instant,
}

// Cache namespaces are process-local. Preserve the exact monotonic deadline
// through Redis instead of reconstructing it from a remaining TTL at read time.
mod cache_deadline {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    fn origin() -> Instant {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        *ORIGIN.get_or_init(Instant::now)
    }

    pub fn serialize<S: Serializer>(deadline: &Instant, serializer: S) -> Result<S::Ok, S::Error> {
        let origin = origin();
        let before_origin = *deadline < origin;
        let offset = if before_origin {
            origin.duration_since(*deadline)
        } else {
            deadline.duration_since(origin)
        };
        let nanos = u64::try_from(offset.as_nanos()).map_err(serde::ser::Error::custom)?;
        (before_origin, nanos).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Instant, D::Error> {
        let (before_origin, nanos) = <(bool, u64)>::deserialize(deserializer)?;
        let offset = Duration::from_nanos(nanos);
        let origin = origin();
        let deadline = if before_origin {
            origin.checked_sub(offset)
        } else {
            origin.checked_add(offset)
        };
        deadline.ok_or_else(|| serde::de::Error::custom("generation cache deadline overflow"))
    }
}

#[derive(Clone)]
pub(super) struct GenerationChainCommit<'a> {
    pub(crate) principal: Principal,
    pub(crate) id: String,
    pub(crate) parent: &'a ActiveGenerationChain,
    pub(crate) request_delta: &'a AiRequest,
    pub(crate) effective_request: Option<&'a AiRequest>,
    pub(crate) response: AiResponse,
    pub(crate) upstream_response_id: Option<String>,
    pub(crate) effective_state: GenerationChainState,
    pub(crate) marker_references: Vec<String>,
    pub(crate) redaction_references: Vec<String>,
}

pub(super) fn generation_cache_key(
    principal: &str,
    id: &TurnNodeId,
    ingress: Option<ProtocolId>,
) -> String {
    // JSON tuples avoid delimiter collisions in Principal or node IDs.
    let ingress =
        ingress.map(|endpoint| (endpoint.protocol.as_str(), endpoint.name, endpoint.version));
    serde_json::to_string(&(
        "hook-input-v1",
        principal,
        id.as_str(),
        RESPONSE_PAYLOAD_VERSION,
        ingress,
    ))
    .expect("generation cache key contains only JSON-serializable identifiers")
}

pub(crate) fn request_has_item_references(request: &AiRequest) -> bool {
    item_reference_ids(&request.items).next().is_some()
}

pub(super) fn item_reference_ids(items: &[AiItem]) -> impl Iterator<Item = &str> {
    items.iter().filter_map(item_reference_id)
}
pub(super) fn request_has_response_artifact_references(request: &AiRequest) -> bool {
    request.items.iter().any(|item| match &item.content {
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Image {
                    source: MediaSource::FileId { file_id, .. },
                    ..
                } if file_id.starts_with("stravia://artifacts/")
            )
        }),
        _ => false,
    })
}

pub(crate) async fn hydrate_response_artifact_references(
    principal: &Principal,
    request: &mut AiRequest,
    artifacts: Option<&dyn stravia_runtime_contract::artifact::ArtifactStore>,
) -> Result<(), String> {
    for message in &mut request.items {
        let MessageContent::Blocks(blocks) = &mut message.content else {
            continue;
        };
        let mut hydrated_artifacts = Vec::new();
        for (block_index, block) in blocks.iter_mut().enumerate() {
            let artifact = match block {
                ContentBlock::Image {
                    source: MediaSource::FileId { file_id, .. },
                    detail,
                    ..
                } if file_id.starts_with("stravia://artifacts/") => {
                    if file_id.contains(['?', '#']) {
                        return Err("item_reference_not_found".to_string());
                    }
                    Some((
                        stravia_runtime_contract::artifact::ArtifactId::from_reference(file_id)
                            .map_err(|_| "item_reference_not_found".to_string())?,
                        detail.clone(),
                    ))
                }
                _ => None,
            };
            let Some((artifact_id, detail)) = artifact else {
                continue;
            };
            let store = artifacts.ok_or_else(|| "item_reference_not_found".to_string())?;
            let reader = store
                .open(principal, &artifact_id)
                .await
                .map_err(|_| "item_reference_not_found".to_string())?;
            *block = ContentBlock::Image {
                source: MediaSource::Url(reader.artifact.reference()),
                detail,
                cache_control: None,
            };
            hydrated_artifacts.push(serde_json::json!({
                "block_index": block_index,
                "artifact_id": artifact_id,
            }));
        }
        if !hydrated_artifacts.is_empty() {
            message
                .meta
                .get_or_insert_with(Default::default)
                .insert_graph_extension(
                    "__stravia_artifact_references",
                    serde_json::Value::Array(hydrated_artifacts),
                )
                .expect("artifact reference key is not reserved");
        }
    }
    Ok(())
}

pub(crate) fn request_preserves_upstream_response(request: &AiRequest) -> bool {
    request.parameters.store.unwrap_or(false)
}

/// discover_prefix 一次调用内不变的核验输入：借用于调用方已算好的投影与
/// 指纹，避免逐候选重复计算或克隆。
struct PrefixVerifyContext<'a> {
    prefix_units: &'a [u32],
    controls_fingerprint: &'a str,
    client_request: &'a AiRequest,
    leading_control_items: usize,
}

impl GenerationChainStore {
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_turn_chain(
        turn_chain: Arc<dyn TurnChainStore>,
        runtime_cache: RuntimeCache,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        Self {
            turn_chain,
            sql_turn_chain: None,
            retention,
            runtime_cache,
            flights: Default::default(),
        }
    }

    pub(super) fn from_sql_turn_chain(
        sql_turn_chain: Arc<crate::turn_chain::SqlTurnChainStore>,
        runtime_cache: RuntimeCache,
        retention: crate::history_retention::HistoryRetention,
    ) -> Self {
        let turn_chain: Arc<dyn TurnChainStore> = Arc::clone(&sql_turn_chain) as _;
        Self {
            turn_chain,
            sql_turn_chain: Some(sql_turn_chain),
            retention,
            runtime_cache,
            flights: Default::default(),
        }
    }

    /// Rebuild derived Generation prefix indexes before accepting requests.
    /// The store visits each ancestor once; the fold retains only its hash and count.
    pub(super) async fn rebuild_prefixes(&self) -> Result<(), TurnUnavailable> {
        let mut rebuild = PrefixRebuild::default();
        if let Some(sql_store) = self.sql_turn_chain.as_ref() {
            return sql_store
                .rebuild_prefixes_batched(
                    GENERATION_PREFIX_NAMESPACE,
                    Some(prefix_rebuild_slot_filter),
                    Some(("history_index", "Rebuilding history index")),
                    &mut |node, completed_at| rebuild.decode(node, completed_at),
                )
                .await;
        }
        self.turn_chain
            .rebuild_prefixes(GENERATION_PREFIX_NAMESPACE, &mut |node, completed_at| {
                rebuild.decode(node, completed_at)
            })
            .await
    }

    pub fn allocate_id(&self) -> String {
        TurnNodeId::response().to_string()
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.references.resolve_available",
        skip_all
    )]
    pub async fn resolve_available_item_references(
        &self,
        principal: &Principal,
        items: &mut [AiItem],
        ingress: ProtocolId,
    ) -> Result<(), String> {
        let response_ids = item_reference_node_ids(ingress, items);
        let mut persisted = Vec::new();
        for response_id in response_ids {
            let Ok(nodes) = self
                .turn_chain
                .materialize(
                    principal,
                    TurnNodeKind::Response,
                    &TurnNodeId::new(response_id),
                )
                .await
            else {
                continue;
            };
            persisted.extend(
                nodes
                    .into_iter()
                    .map(super::materialize::decode_response_node)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| "item_reference_not_found".to_string())?,
            );
        }
        resolve_item_references(items, &persisted, Some(ingress))
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.parent.resolve",
        skip_all
    )]
    pub async fn materialize_parent(
        &self,
        principal: &Principal,
        request: &mut AiRequest,
    ) -> Result<ActiveGenerationChain, String> {
        request.normalize_parameters();
        let not_found = if request_has_item_references(request) {
            "item_reference_not_found"
        } else {
            "previous_response_not_found"
        };
        let previous_id = request
            .parameters
            .continuation
            .as_ref()
            .and_then(|continuation| continuation.previous_response_id())
            .map(str::to_owned);
        let Some(previous_id) = previous_id else {
            if !request_has_item_references(request) {
                return Ok(ActiveGenerationChain::default());
            }
            let ingress = ProtocolTransform::inferred_ingress(request)
                .ok_or_else(|| not_found.to_string())?;
            let response_ids = item_reference_node_ids(ingress, &request.items);
            let mut persisted = Vec::new();
            for response_id in response_ids {
                let nodes = self
                    .turn_chain
                    .materialize(
                        principal,
                        TurnNodeKind::Response,
                        &TurnNodeId::new(response_id),
                    )
                    .await
                    .map_err(|_| not_found.to_string())?;
                persisted.extend(
                    nodes
                        .into_iter()
                        .map(super::materialize::decode_response_node)
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| not_found.to_string())?,
                );
            }
            resolve_item_references(&mut request.items, &persisted, Some(ingress))?;
            return Ok(ActiveGenerationChain::default());
        };
        self.materialize_parent_id(principal, &previous_id, request)
            .await
    }

    pub async fn discover_parent(
        &self,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<DiscoveredGenerationPrefix>, TurnUnavailable> {
        self.discover_prefix(principal, request, false, workspace)
            .await
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.parent.discover_prefix",
        skip_all,
        fields(candidate_count = 0_u64)
    )]
    pub(super) async fn discover_prefix(
        &self,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
        allow_complete_window: bool,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<DiscoveredGenerationPrefix>, TurnUnavailable> {
        // 将分批查询和候选重放的状态隔离在堆上，避免深层准入调用栈逐层内嵌该 Future。
        Box::pin(self.discover_prefix_from(principal, request, 1, allow_complete_window, workspace))
            .await
    }

    pub(super) async fn discover_prefix_from(
        &self,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
        min_item_len: usize,
        allow_complete_window: bool,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<DiscoveredGenerationPrefix>, TurnUnavailable> {
        let snapshot = Arc::clone(request);
        let client_request = canonical_client_history_request(&snapshot);
        let leading_control_items = request.items.len() - client_request.items.len();
        let limit = client_request
            .items
            .len()
            .saturating_sub(usize::from(!allow_complete_window));
        let min_len = min_item_len.max(1);
        if limit == 0 || min_len > limit {
            return Ok(None);
        }
        let can_cache_for_admission = matches!(client_request, Cow::Borrowed(_));
        let prefix_view = can_cache_for_admission.then(|| {
            stravia_runtime_contract::protocol::ir::CanonicalPrefixView::for_request(
                workspace.last_hash_cache.as_ref(),
                &snapshot,
            )
        });
        let controls_hash = prefix_view.as_ref().map_or_else(
            || {
                stravia_runtime_contract::protocol::ir::canonical::history_request_controls_hash(
                    &client_request,
                )
            },
            stravia_runtime_contract::protocol::ir::CanonicalPrefixView::history_controls_hash,
        );
        let controls_fingerprint =
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(&controls_hash);
        let session_fingerprint = generation_session_fingerprint(&client_request);
        let mut context_fingerprints = Vec::with_capacity(limit - min_len + 1);
        let mut prefix_units = Vec::with_capacity(limit);
        let cached = prefix_view
            .as_ref()
            .map(DiscoveryHashCache::history_prefixes);
        let (mut context, mut semantic_units) =
            stravia_runtime_contract::protocol::ir::canonical::history_context_hash_with_count(&[]);
        for (idx, item) in client_request.items[..limit].iter().enumerate() {
            let item_len = idx + 1;
            (context, semantic_units) = if let Some(prefixes) = cached {
                prefixes[item_len]
            } else {
                // 剥离控制项后投影与原请求不同，不得读取原快照的滚动摘要。
                let (next, units) = item.append_history(&context);
                (next, semantic_units + units)
            };
            let units = u32::try_from(semantic_units).unwrap_or(u32::MAX);
            prefix_units.push(units);
            if item_len >= min_len {
                context_fingerprints.push((context, units));
            }
        }
        if prefix_view.is_some() {
            workspace.last_hash_cache = prefix_view;
        }

        let mut candidate_count = 0_u64;
        let context = PrefixVerifyContext {
            prefix_units: &prefix_units,
            controls_fingerprint: &controls_fingerprint,
            client_request: &client_request,
            leading_control_items,
        };
        let session_namespace = format!("{GENERATION_PREFIX_NAMESPACE}session");
        let mut verified_session_ids = std::collections::HashSet::new();
        // 同会话层必须先查完；不能让较长的跨会话投影抢在它之前。
        for session in session_fingerprint
            .as_ref()
            .into_iter()
            .map(Some)
            .chain([None])
        {
            let mut remaining = context_fingerprints.as_slice();
            // 连续对话先探测最长窗口；回退按倍增批量读取，避免无匹配时逐项往返。
            let mut batch = 1usize;
            while !remaining.is_empty() {
                let mut start = remaining.len().saturating_sub(batch);
                while start > 0 && remaining[start - 1].1 == remaining[start].1 {
                    start -= 1;
                }
                // 热续接通常只需要最长一项；仅将本批摘要转成持久索引的十六进制。
                let fingerprints = remaining[start..]
                    .iter()
                    .map(|(hash, units)| {
                        (
                            stravia_runtime_contract::protocol::ir::canonical::hash_hex(hash),
                            *units,
                        )
                    })
                    .collect();
                remaining = &remaining[..start];
                batch = batch.saturating_mul(4).max(16);
                let projection =
                    stravia_runtime_contract::turn_chain::ReusablePrefixProjectionQuery {
                        version:
                            stravia_runtime_contract::turn_chain::REUSABLE_PREFIX_PROJECTION_VERSION,
                        controls_fingerprint: controls_fingerprint.clone(),
                        context_fingerprints: fingerprints,
                    };
                if let Some(session_fingerprint) = session {
                    let fingerprints = projection
                        .context_fingerprints
                        .iter()
                        .map(|(_, item_count)| (session_fingerprint.clone(), *item_count))
                        .collect();
                    let candidates = self
                        .turn_chain
                        .find_reusable_prefixes(
                            principal,
                            TurnNodeKind::Response,
                            &ReusablePrefixQuery {
                                namespace: session_namespace.clone(),
                                fingerprints,
                                projection: Some(projection.clone()),
                            },
                        )
                        .await?;
                    candidate_count += candidates.len() as u64;
                    tracing::Span::current().record("candidate_count", candidate_count);
                    verified_session_ids.extend(candidates.iter().map(|c| c.node_id.clone()));
                    if let Some(prefix) = self
                        .verify_prefix_candidates(
                            principal, &context, candidates, request, workspace,
                        )
                        .await?
                    {
                        return Ok(Some(prefix));
                    }
                    continue;
                }

                let exact = ReusablePrefixQuery {
                    namespace: format!("{}{}", GENERATION_PREFIX_NAMESPACE, controls_fingerprint),
                    projection: Some(projection.clone()),
                    fingerprints: projection.context_fingerprints.clone(),
                };
                let (mut candidates, cross_session) = if let Some(store) = &self.sql_turn_chain
                    && let Some(batch) = store
                        .generation_prefix_batch(principal, &exact, &session_namespace)
                        .await?
                {
                    batch
                } else {
                    let direct = self
                        .turn_chain
                        .find_reusable_prefixes(principal, TurnNodeKind::Response, &exact)
                        .await?;
                    let cross = self
                        .turn_chain
                        .find_reusable_prefixes_by_projection(
                            principal,
                            TurnNodeKind::Response,
                            &session_namespace,
                            &projection,
                        )
                        .await?;
                    (direct, cross)
                };
                if !cross_session.is_empty() {
                    let seen = &mut verified_session_ids;
                    seen.extend(candidates.iter().map(|c| c.node_id.clone()));
                    for candidate in cross_session {
                        if seen.insert(candidate.node_id.clone()) {
                            candidates.push(candidate);
                        }
                    }
                    candidates.sort_by(|left, right| {
                        right
                            .item_count
                            .cmp(&left.item_count)
                            .then_with(|| right.completed_at.cmp(&left.completed_at))
                            .then_with(|| right.node_id.as_str().cmp(left.node_id.as_str()))
                    });
                }
                candidate_count += candidates.len() as u64;
                tracing::Span::current().record("candidate_count", candidate_count);
                if let Some(prefix) = self
                    .verify_prefix_candidates(principal, &context, candidates, request, workspace)
                    .await?
                {
                    return Ok(Some(prefix));
                }
            }
        }
        Ok(None)
    }

    pub(super) async fn list_recent_response_ids(
        &self,
        principal: &Principal,
        since_created_at: i64,
        limit: usize,
    ) -> Result<Vec<TurnNodeId>, String> {
        self.turn_chain
            .list_recent_turn_ids(principal, TurnNodeKind::Response, since_created_at, limit)
            .await
            .map_err(|error| error.to_string())
    }

    /// 索引命中只证明指纹相等：units、controls 与前缀投影逐项复核一致才算
    /// 胜出，候选间保持层内 SQL 顺序。
    async fn verify_prefix_candidates(
        &self,
        principal: &Principal,
        context: &PrefixVerifyContext<'_>,
        candidates: Vec<stravia_runtime_contract::turn_chain::ReusablePrefixCandidate>,
        request: &mut Arc<AiRequest>,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<DiscoveredGenerationPrefix>, TurnUnavailable> {
        for candidate in candidates {
            let matched_units = usize::try_from(candidate.item_count).unwrap_or(usize::MAX);
            // prefix_units 已带累计 units，直接定位前缀边界，不再对
            // client_items 做第二次逐 item 投影。饱和到 u32::MAX 的相等由
            // 下方 items_equal 兜底，语义不变。
            let matched_items = context
                .prefix_units
                .iter()
                .position(|units| *units as usize >= matched_units)
                .filter(|index| context.prefix_units[*index] as usize == matched_units)
                .map(|index| index + 1);
            let Some(matched_items) = matched_items else {
                continue;
            };
            let materialized = self
                .materialize_discovery_generation(principal, &candidate.node_id, workspace)
                .await?;
            // 便宜的标量比较先短路：fingerprint 相等只是索引命中，units 与
            // controls 相同才值得对两侧前缀做完整 canonical 投影比较。
            let history_matches = materialized.client_history.as_ref().is_some_and(|history| {
                history.controls_fingerprint == context.controls_fingerprint
            }) && materialized.client_item_units == matched_units
                && items_equal(
                    &materialized.client_items,
                    &context.client_request.items[..matched_items],
                );
            if !history_matches {
                // Ordinary discovery pays no admission cost when its first actual
                // candidate wins. Native multi-stage discovery is already enabled.
                workspace.enable(principal);
                continue;
            }
            let matched_request_items = context.leading_control_items + matched_items;
            let mut delta = clone_request_delta(request, matched_request_items);
            remap_client_tool_result_ids(
                &mut delta.items,
                &materialized.client_items,
                &materialized.effective_items,
            );
            delta.meta.vendor.ingress.insert(
                VERIFIED_HISTORY_REPLAY_META.into(),
                serde_json::Value::Bool(true),
            );
            // 快路径直接消费已核验的 Arc 只为省掉同节点的第二次 cache_get/
            // load；引用需要全祖先目录（window 不是 catalog）、ingress 语义和
            // item_reference_not_found，过期需保留 TTL 拒绝语义，两者都交给
            // materialize_parent_id 的原始路径。
            let active = if request_has_item_references(&delta)
                || materialized.expires_at <= std::time::Instant::now()
            {
                self.materialize_parent_id(principal, candidate.node_id.as_str(), &mut delta)
                    .await
            } else {
                Self::adopt_materialized_parent(
                    candidate.node_id.as_str(),
                    materialized.as_ref(),
                    None,
                    None,
                    &mut delta,
                )
            }
            .map_err(TurnUnavailable::Decode)?;
            // 只有同一份原始输入与同一份已授权物化窗口才可携带证明。
            // Gemini 重排、控制项剥离、重新物化等情况继续走完整比对。
            let verified = workspace
                .clone_hash_cache_for(request)
                .filter(|view| {
                    view.matches(context.client_request)
                        && context.leading_control_items == 0
                        && Arc::ptr_eq(&active.parent_client_items, &materialized.client_items)
                        && Arc::ptr_eq(
                            &active.parent_effective_items,
                            &materialized.effective_items,
                        )
                })
                .map(|admission| VerifiedParentPrefix {
                    admission,
                    matched_items,
                    client_parent: Arc::clone(&active.parent_client_items),
                    effective_parent: Arc::clone(&active.parent_effective_items),
                    effective: None,
                });
            *request = Arc::new(delta);
            return Ok(Some(DiscoveredGenerationPrefix {
                active,
                verified,
                matched_items: matched_request_items,
            }));
        }
        Ok(None)
    }

    pub(super) async fn visit_ancestor_client_items(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
        workspace: &mut DiscoveryWorkspace,
        visit: impl FnMut(&str, &[Cow<'_, AiItem>], usize),
    ) -> anyhow::Result<bool> {
        if let Some(sql) = self.sql_turn_chain.as_deref() {
            // 缓存不能证明祖先仍存活。先由 SQL 核验整链，再复用已核验的父窗口。
            workspace
                .visit_client_items_filtered(
                    sql,
                    principal,
                    id,
                    |parent| self.peek_generation(&principal.continuation_key(), parent),
                    visit,
                )
                .await
        } else {
            workspace
                .visit_client_items(self.turn_chain.as_ref(), principal, id, visit)
                .await
        }
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.parent.compaction_source",
        skip_all,
        fields(candidate_count)
    )]
    pub(super) async fn compaction_source_from_items(
        &self,
        principal: &Principal,
        request: &AiRequest,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Option<(usize, String)>, BeginError> {
        let request = canonical_client_history_request(request);
        let mut candidate_order: Vec<String> = Vec::new();
        let mut candidate_positions: HashMap<String, Vec<usize>> = HashMap::new();
        for (position, item) in request.items.iter().enumerate().rev() {
            let Some(id) = item.id_ref().and_then(
                stravia_protocol_codec::codec::open_responses::formatter::response_id_from_gateway_item_id,
            ) else {
                continue;
            };
            candidate_positions
                .entry(id.clone())
                .or_insert_with(|| {
                    candidate_order.push(id);
                    Vec::new()
                })
                .push(position);
        }
        tracing::Span::current().record("candidate_count", candidate_order.len() as u64);
        if candidate_order.is_empty() {
            return Ok(None);
        }

        let mut evaluated: HashSet<String> = HashSet::with_capacity(candidate_order.len());
        let mut source: Option<(usize, String)> = None;
        let principal_key = principal.continuation_key();

        let evaluate_step = |node_id: &str,
                             client_items: &[Cow<'_, AiItem>],
                             matcher: &mut StreamingPrefixMatcher<'_>,
                             evaluated: &mut HashSet<String>,
                             source: &mut Option<(usize, String)>|
         -> Result<(), BeginError> {
            evaluated.insert(node_id.to_owned());
            let count = client_items.len();
            // Compact instructions govern a new operation. A gateway-owned output identity
            // plus its complete client prefix proves the source without reusing its controls.
            if count <= request.items.len()
                && let Some(positions) = candidate_positions.get(node_id)
                && positions.iter().any(|&pos| {
                    pos < count && client_items[pos].id_ref() == request.items[pos].id_ref()
                })
                && matcher.matches_prefix(count)
            {
                if source
                    .as_ref()
                    .is_some_and(|(best, other)| count == *best && node_id != other)
                {
                    return Err(BeginError::CompactionConflict);
                }
                if source.as_ref().is_none_or(|(best, _)| count > *best) {
                    *source = Some((count, node_id.to_owned()));
                }
            }
            Ok(())
        };

        let evaluate_discovery_chain = |nodes: &[Arc<DecodedDiscoveryNode>],
                                        evaluated: &mut HashSet<String>,
                                        source: &mut Option<(usize, String)>|
         -> Result<(), BeginError> {
            let mut client_items: Vec<Cow<'_, AiItem>> = Vec::new();
            let mut matcher = StreamingPrefixMatcher::new(&request.items);
            for node in nodes {
                let mut persisted = Cow::Borrowed(&node.persisted);
                let (replace, input, output) = client_history_parts(&mut persisted);
                if replace {
                    client_items.clear();
                    matcher.reset();
                }
                match input {
                    Cow::Borrowed(items) => {
                        for item in items {
                            matcher.push(item.as_ref());
                            client_items.push(Cow::Borrowed(item.as_ref()));
                        }
                    }
                    Cow::Owned(items) => {
                        for item in items {
                            let owned = item.into_owned();
                            matcher.push(&owned);
                            client_items.push(Cow::Owned(owned));
                        }
                    }
                }
                match output {
                    Cow::Borrowed(items) => {
                        for item in items {
                            matcher.push(item.as_ref());
                            client_items.push(Cow::Borrowed(item.as_ref()));
                        }
                    }
                    Cow::Owned(items) => {
                        for item in items {
                            let owned = item.into_owned();
                            matcher.push(&owned);
                            client_items.push(Cow::Owned(owned));
                        }
                    }
                }
                evaluate_step(
                    node.id.as_str(),
                    &client_items,
                    &mut matcher,
                    evaluated,
                    source,
                )?;
            }
            Ok(())
        };

        let evaluate_client_chain = |nodes: &[Arc<DecodedClientNode>],
                                     evaluated: &mut HashSet<String>,
                                     source: &mut Option<(usize, String)>|
         -> Result<(), BeginError> {
            let mut client_items: Vec<Cow<'_, AiItem>> = Vec::new();
            let mut matcher = StreamingPrefixMatcher::new(&request.items);
            for node in nodes {
                if node.replace {
                    client_items.clear();
                    matcher.reset();
                }
                for item in node.input.iter().chain(&node.output) {
                    matcher.push(item.as_ref());
                    client_items.push(Cow::Borrowed(item.as_ref()));
                }
                evaluate_step(
                    node.id.as_str(),
                    &client_items,
                    &mut matcher,
                    evaluated,
                    source,
                )?;
            }
            Ok(())
        };

        for id in candidate_order {
            if evaluated.contains(&id) {
                continue;
            }
            let node_id = TurnNodeId::new(&id);
            if let Some((nodes, _)) =
                workspace.chain(principal, &node_id, std::time::Instant::now())
            {
                evaluate_discovery_chain(&nodes, &mut evaluated, &mut source)?;
            } else if let Some(materialized) = self
                .materialization_cache_get(&principal_key, &node_id)
                .await
            {
                evaluated.insert(id.clone());
                let count = materialized.client_items.len();
                if count <= request.items.len()
                    && let Some(positions) = candidate_positions.get(&id)
                    && positions.iter().any(|&pos| {
                        pos < count
                            && materialized.client_items[pos].id_ref()
                                == request.items[pos].id_ref()
                    })
                    && stravia_runtime_contract::protocol::ir::canonical::history_item_refs_equal(
                        materialized.client_items.iter().map(AsRef::as_ref),
                        &request.items[..count],
                    )
                {
                    if source
                        .as_ref()
                        .is_some_and(|(best, other)| count == *best && id != *other)
                    {
                        return Err(BeginError::CompactionConflict);
                    }
                    if source.as_ref().is_none_or(|(best, _)| count > *best) {
                        source = Some((count, id.clone()));
                    }
                    // 既然头节点已通过缓存验证匹配，所有严格短于它的同链祖先不可能胜出或触发同长冲突。
                    for ancestor in &materialized.shorter_ancestor_ids {
                        evaluated.insert(ancestor.clone());
                    }
                }
            } else if let Some(sql) = self.sql_turn_chain.as_deref() {
                match workspace
                    .read_client_nodes(sql, principal, &node_id, |_| None)
                    .await
                {
                    Ok(nodes) => {
                        evaluate_client_chain(&nodes, &mut evaluated, &mut source)?;
                    }
                    Err(TurnUnavailable::Unavailable) => {
                        evaluated.insert(id);
                    }
                    Err(error) => return Err(BeginError::compaction_read(error)),
                }
            } else if workspace.is_enabled_for(principal) {
                let (nodes, chain) = match workspace
                    .read(self.turn_chain.as_ref(), principal, &node_id)
                    .await
                {
                    Ok(chain) => chain,
                    Err(TurnUnavailable::Unavailable) => {
                        evaluated.insert(id);
                        continue;
                    }
                    Err(error) => return Err(BeginError::compaction_read(error)),
                };
                evaluate_discovery_chain(&nodes, &mut evaluated, &mut source)?;
                workspace.retain(principal, &nodes, &chain);
            } else {
                let chain = match self
                    .turn_chain
                    .materialize_with_expiry(principal, TurnNodeKind::Response, &node_id)
                    .await
                {
                    Ok(chain) => chain,
                    Err(TurnUnavailable::Unavailable) => {
                        evaluated.insert(id);
                        continue;
                    }
                    Err(error) => return Err(BeginError::compaction_read(error)),
                };
                let nodes = chain
                    .nodes
                    .into_iter()
                    .map(|node| {
                        decode_client_node(node)
                            .map(Arc::new)
                            .map_err(|_| BeginError::CompactionUnavailable)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                evaluate_client_chain(&nodes, &mut evaluated, &mut source)?;
            }
        }
        Ok(source)
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.parent.source",
        skip_all
    )]
    pub(super) async fn source_parent(
        &self,
        principal: &Principal,
        parent_id: &str,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<ActiveGenerationChain, TurnUnavailable> {
        let id = TurnNodeId::new(parent_id);
        let (nodes, expires_at) = match workspace.chain(principal, &id, std::time::Instant::now()) {
            Some(chain) => chain,
            None if workspace.is_enabled_for(principal) => {
                let (nodes, chain) = workspace
                    .read(self.turn_chain.as_ref(), principal, &id)
                    .await?;
                // Source metadata needs no execution replay. Fold only while a
                // successful result can still admit reusable decoded nodes.
                if workspace
                    .context
                    .as_ref()
                    .is_some_and(|context| context.admission_open())
                {
                    workspace
                        .fold(principal, &nodes, &chain, self.retention.days())
                        .map_err(TurnUnavailable::Decode)?;
                }
                (nodes, chain.expires_at)
            }
            None => {
                // Explicit-parent preparation has no discovery cache. Resolve
                // source identity freshly without adopting old execution state.
                let chain = self
                    .turn_chain
                    .materialize_with_expiry(principal, TurnNodeKind::Response, &id)
                    .await?;
                let nodes = chain
                    .nodes
                    .into_iter()
                    .map(DiscoveryWorkspace::decode_node)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(TurnUnavailable::Decode)?;
                (nodes, chain.expires_at)
            }
        };
        let root_id = nodes.first().map(|node| node.id.to_string());
        let mut compaction_record_ids = Vec::new();
        for node in &nodes {
            compaction_record_ids.extend_from_slice(&node.persisted.compaction_record_ids);
        }
        compaction_record_ids.sort();
        compaction_record_ids.dedup();
        let parent_target_key = nodes
            .last()
            .map(|node| &node.persisted.effective_state.selected_target_key)
            .filter(|key| !key.is_empty())
            .cloned();
        Ok(ActiveGenerationChain {
            root_id,
            parent_id: Some(parent_id.to_owned()),
            parent_target_key,
            parent_prompt_admission_id: nodes
                .last()
                .and_then(|node| node.persisted.effective_state.prompt_admission_id.clone()),
            parent_prompt_metadata: nodes
                .last()
                .and_then(|node| node.persisted.effective_state.prompt_metadata.clone()),
            parent_prompt_zero_proven: nodes
                .last()
                .is_some_and(|node| node.persisted.effective_state.prompt_zero_proven()),
            parent_atomic_checkpoint_id: nodes
                .last()
                .and_then(|node| node.persisted.effective_state.atomic_checkpoint_id.clone()),
            parent_virtual_window: nodes
                .last()
                .and_then(|node| node.persisted.effective_state.virtual_window),
            parent_logical_turn: nodes
                .last()
                .and_then(|node| node.persisted.effective_state.logical_turn),
            parent_expires_at: (expires_at > std::time::Instant::now()).then_some(expires_at),
            compaction_record_ids,
            ..ActiveGenerationChain::default()
        })
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.parent.materialize",
        skip_all
    )]
    async fn materialize_parent_id(
        &self,
        principal: &Principal,
        parent_id: &str,
        request: &mut AiRequest,
    ) -> Result<ActiveGenerationChain, String> {
        let has_references = request_has_item_references(request);
        let not_found = if has_references {
            "item_reference_not_found"
        } else {
            "previous_response_not_found"
        };
        let ingress = ProtocolTransform::inferred_ingress(request);
        let id = TurnNodeId::new(parent_id);
        let (materialized, catalog) = if has_references {
            let (materialized, catalog) = self
                .materialize_generation_with_catalog(principal, &id, ingress, not_found)
                .await?;
            (materialized, Some(catalog?))
        } else {
            (
                self.materialize_generation(principal, &id)
                    .await
                    .map_err(|_| not_found.to_string())?,
                None,
            )
        };
        Self::adopt_materialized_parent(parent_id, &materialized, catalog, ingress, request)
    }

    /// 供已持有核验结果的调用方（显式 previous_response_id 与
    /// discover_prefix 胜出候选）直接投影父代，避免重复取回同一节点。
    /// `catalog`/`ingress` 仅供 ItemReference 解析，无引用时传 None。
    fn adopt_materialized_parent(
        parent_id: &str,
        materialized: &MaterializedGeneration,
        catalog: Option<Arc<Vec<FrozenItem>>>,
        ingress: Option<ProtocolId>,
        request: &mut AiRequest,
    ) -> Result<ActiveGenerationChain, String> {
        let mut new_messages = std::mem::take(&mut request.items);
        if let Some(catalog) = catalog {
            resolve_catalog_references(&mut new_messages, &catalog, ingress)?;
        }
        if let Some(config) = &materialized.effective_request {
            config.apply_missing_to(request);
        }
        // Execution needs the public owned IR; this is the only deep copy of
        // the effective window on adoption. Parent state keeps shared handles.
        request.items = Vec::with_capacity(materialized.effective_items.len() + new_messages.len());
        request.items.extend(
            materialized
                .effective_items
                .iter()
                .map(|item| item.as_ref().clone()),
        );
        request.items.extend(new_messages);
        let instructions_present = request
            .parameters
            .resets(stravia_runtime_contract::protocol::ir::ParameterReset::Instructions);
        if request.instructions.is_none() && !instructions_present {
            request.instructions = materialized.effective_system.clone();
        }
        crate::router::clear_previous_response_id(request);
        Ok(ActiveGenerationChain {
            root_id: Some(materialized.root_id.clone()),
            parent_id: Some(parent_id.to_owned()),
            parent_upstream_response_id: materialized.upstream_response_id.clone(),
            parent_state: Some(materialized.effective_state.clone()),
            parent_prompt_admission_id: materialized.effective_state.prompt_admission_id.clone(),
            parent_prompt_metadata: materialized.effective_state.prompt_metadata.clone(),
            parent_prompt_zero_proven: materialized.effective_state.prompt_zero_proven(),
            parent_atomic_checkpoint_id: materialized.effective_state.atomic_checkpoint_id.clone(),
            parent_virtual_window: materialized.effective_state.virtual_window,
            parent_logical_turn: materialized.effective_state.logical_turn,
            ordinal_delta_unproven: false,
            parent_target_key: None,
            parent_expires_at: (materialized.expires_at > std::time::Instant::now())
                .then_some(materialized.expires_at),
            media_turn_messages: materialized.media_turn_messages.clone(),
            parent_effective_items: materialized.effective_items.clone(),
            processed_input_items: materialized.processed_input_items,
            parent_client_items: Arc::clone(&materialized.client_items),
            parent_client_context: materialized.client_context(),
            replace_effective_history: false,
            replacement_client_items: None,
            compaction_input_range: None,
            fresh_inline_states: Vec::new(),
            compaction_record_ids: materialized.compaction_record_ids.clone(),
        })
    }

    pub(super) async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, String> {
        self.turn_chain
            .redaction_references(principal, id)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn load_generation_chain(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<stravia_runtime_contract::turn_chain::MaterializedTurnChain, TurnUnavailable> {
        use tracing::Instrument as _;
        let span = tracing::info_span!(target: "stravia::perf", "generation_chain.history.load", status = tracing::field::Empty);
        let chain = self
            .turn_chain
            .materialize_with_expiry(principal, TurnNodeKind::Response, id)
            .instrument(span.clone())
            .await;
        span.record("status", if chain.is_ok() { "completed" } else { "error" });
        chain
    }

    async fn materialize_generation_with_catalog(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
        ingress: Option<ProtocolId>,
        not_found: &str,
    ) -> Result<
        (
            Arc<MaterializedGeneration>,
            Result<Arc<Vec<FrozenItem>>, String>,
        ),
        String,
    > {
        let principal_key = principal.continuation_key();
        let cached = self.materialization_cache_get(&principal_key, id).await;
        crate::performance::record_generation_cache_access(cached.is_some());
        if let Some(materialized) = cached {
            if let Some(catalog) = self
                .materialization_catalog_get(&principal_key, id, ingress)
                .await
            {
                return Ok((materialized, catalog));
            }
            let chain = self
                .load_generation_chain(principal, id)
                .await
                .map_err(|_| not_found.to_string())?;
            let expires_at = chain.expires_at.min(materialized.expires_at);
            let mut catalog = Ok(Vec::new());
            for node in chain.nodes {
                let (_, node) = super::materialize::decode_response_node(node)
                    .map_err(|_| not_found.to_string())?;
                if let Ok(items) = catalog.as_mut()
                    && let Err(error) = append_history_catalog_node(items, &node, ingress)
                {
                    catalog = Err(error);
                }
            }
            let catalog = catalog.map(Arc::new);
            self.materialization_catalog_insert(
                &principal_key,
                id,
                ingress,
                catalog.clone(),
                expires_at,
            )
            .await;
            return Ok((materialized, catalog));
        }
        let chain = self
            .load_generation_chain(principal, id)
            .await
            .map_err(|_| not_found.to_string())?;
        let (materialized, catalog) = materialize_generation_nodes_with_catalog(
            chain.nodes,
            chain.expires_at,
            self.retention.days(),
            ingress,
        )
        .map_err(|_| not_found.to_string())?;
        let materialized = Arc::new(materialized);
        self.materialization_cache_insert(
            principal_key.clone(),
            id.clone(),
            Arc::clone(&materialized),
        )
        .await;
        let catalog = catalog.map(Arc::new);
        self.materialization_catalog_insert(
            &principal_key,
            id,
            ingress,
            catalog.clone(),
            materialized.expires_at,
        )
        .await;
        Ok((materialized, catalog))
    }

    pub(super) async fn materialize_discovery_generation(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
        workspace: &mut DiscoveryWorkspace,
    ) -> Result<Arc<MaterializedGeneration>, TurnUnavailable> {
        if !workspace.is_enabled_for(principal) {
            return self.materialize_generation(principal, id).await;
        }
        if let Some((nodes, expires_at)) = workspace.chain(principal, id, std::time::Instant::now())
        {
            return materialize_discovery_nodes(&nodes, expires_at, self.retention.days())
                .map(Arc::new)
                .map_err(TurnUnavailable::Decode);
        }
        // SQL 发现与直接读取都按 generation_replay_slot_plan 加载同一 Response 投影。
        // 工作区已有的局部链和带 catalog 的投影不进入这个单飞槽。
        if self.sql_turn_chain.is_some() {
            return self.materialize_generation(principal, id).await;
        }
        let principal_key = principal.continuation_key();
        if let Some(materialized) = self.materialization_cache_get(&principal_key, id).await {
            crate::performance::record_generation_cache_access(true);
            return Ok(materialized);
        }
        crate::performance::record_generation_cache_access(false);
        let (nodes, chain) = workspace
            .read(self.turn_chain.as_ref(), principal, id)
            .await?;
        let materialized = Arc::new(
            workspace
                .fold(principal, &nodes, &chain, self.retention.days())
                .map_err(TurnUnavailable::Decode)?,
        );
        self.materialization_cache_insert(principal_key, id.clone(), Arc::clone(&materialized))
            .await;
        Ok(materialized)
    }

    pub(super) async fn materialize_generation(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Arc<MaterializedGeneration>, TurnUnavailable> {
        let principal_key = principal.continuation_key();
        if let Some(materialized) = self.materialization_cache_get(&principal_key, id).await {
            crate::performance::record_generation_cache_access(true);
            return Ok(materialized);
        }
        crate::performance::record_generation_cache_access(false);
        let flight = self.flights.join(&principal_key, id);
        flight
            .value
            .get_or_try_init(|| async {
                // 第一次 miss 到注册之间，上一轮加载可能已经结束并退出。
                if let Some(value) = self.materialization_cache_get(&principal_key, id).await {
                    return Ok(value);
                }
                let materialized = if let Some(sql) = self.sql_turn_chain.as_deref() {
                    self.load_pruned_generation(sql, principal, &principal_key, id)
                        .await?
                } else {
                    let chain = self.load_generation_chain(principal, id).await?;
                    Arc::new(
                        materialize_generation_nodes(
                            chain.nodes,
                            chain.expires_at,
                            self.retention.days(),
                        )
                        .map_err(TurnUnavailable::Decode)?,
                    )
                };
                self.materialization_cache_insert(
                    principal_key,
                    id.clone(),
                    Arc::clone(&materialized),
                )
                .await;
                Ok(materialized)
            })
            .await
            .cloned()
    }

    async fn load_pruned_generation(
        &self,
        sql: &crate::turn_chain::SqlTurnChainStore,
        principal: &Principal,
        principal_key: &str,
        id: &TurnNodeId,
    ) -> Result<Arc<MaterializedGeneration>, TurnUnavailable> {
        use tracing::Instrument as _;
        let span = tracing::info_span!(
            target: "stravia::perf",
            "generation_chain.history.load",
            status = tracing::field::Empty
        );
        let chain = sql
            .materialize_with_expiry_chain_filtered(
                principal,
                TurnNodeKind::Response,
                id,
                generation_replay_slot_plan,
                |parent_id| self.peek_generation(principal_key, parent_id),
            )
            .instrument(span.clone())
            .await;
        span.record("status", if chain.is_ok() { "completed" } else { "error" });
        let (chain, parent) = chain?;
        materialize_replay_nodes(
            chain.nodes,
            parent.as_deref(),
            chain.expires_at,
            self.retention.days(),
        )
        .map(Arc::new)
        .map_err(TurnUnavailable::Decode)
    }

    /// 物化时按当时 N 记下有效期；命中时按当前 N 平移。N 调小会缩短缓存寿命，
    /// 但读取本身没有时间条件，未命中只是重新读取数据库。
    fn generation_deadline(&self, materialized: &MaterializedGeneration) -> std::time::Instant {
        let now = std::time::Instant::now();
        let remaining = materialized.expires_at.saturating_duration_since(now);
        let delta_days = i64::from(self.retention.days()) - i64::from(materialized.retention_days);
        let remaining = i64::try_from(remaining.as_millis())
            .unwrap_or(i64::MAX)
            .saturating_add(delta_days.saturating_mul(crate::history_retention::DAY_MILLIS));
        if remaining <= 0 {
            now
        } else {
            now + std::time::Duration::from_millis(u64::try_from(remaining).unwrap_or(u64::MAX))
        }
    }

    fn materialization_is_current(&self, value: &MaterializedGeneration) -> bool {
        value.payload_version == RESPONSE_PAYLOAD_VERSION
            && self.generation_deadline(value) > std::time::Instant::now()
    }

    fn peek_generation(
        &self,
        principal: &str,
        id: &TurnNodeId,
    ) -> Option<Arc<MaterializedGeneration>> {
        let key = generation_cache_key(principal, id, None);
        self.runtime_cache
            .peek_local::<MaterializedGeneration>("generation.materialized", &key)
            .filter(|parent| self.materialization_is_current(parent))
    }

    async fn materialization_cache_get(
        &self,
        principal: &str,
        id: &TurnNodeId,
    ) -> Option<Arc<MaterializedGeneration>> {
        let key = generation_cache_key(principal, id, None);
        let materialized = self
            .runtime_cache
            .get::<MaterializedGeneration>("generation.materialized", &key)
            .await?;
        if !self.materialization_is_current(&materialized) {
            self.runtime_cache
                .remove("generation.materialized", &key)
                .await;
            return None;
        }
        Some(materialized)
    }

    async fn materialization_cache_insert(
        &self,
        principal: String,
        id: TurnNodeId,
        materialized: Arc<MaterializedGeneration>,
    ) {
        let ttl = self
            .generation_deadline(&materialized)
            .saturating_duration_since(std::time::Instant::now())
            .min(std::time::Duration::from_secs(30 * 60));
        if ttl.is_zero() || materialized.payload_version != RESPONSE_PAYLOAD_VERSION {
            return;
        }
        let key = generation_cache_key(&principal, &id, None);
        let bytes = materialized.retained_bytes();
        self.runtime_cache
            .put("generation.materialized", &key, materialized, bytes, ttl)
            .await;
    }

    async fn materialization_catalog_get(
        &self,
        principal: &str,
        id: &TurnNodeId,
        ingress: Option<ProtocolId>,
    ) -> Option<Result<Arc<Vec<FrozenItem>>, String>> {
        let key = generation_cache_key(principal, id, ingress);
        let entry = self
            .runtime_cache
            .get::<CachedCatalog>("generation.catalog", &key)
            .await?;
        if entry.expires_at <= std::time::Instant::now() {
            self.runtime_cache.remove("generation.catalog", &key).await;
            return None;
        }
        // Cache hits share the item handles; the catalog is never deep-cloned.
        Some(entry.catalog.clone())
    }

    async fn materialization_catalog_insert(
        &self,
        principal: &str,
        id: &TurnNodeId,
        ingress: Option<ProtocolId>,
        catalog: Result<Arc<Vec<FrozenItem>>, String>,
        expires_at: std::time::Instant,
    ) {
        let ttl = expires_at.saturating_duration_since(std::time::Instant::now());
        if ttl.is_zero() {
            return;
        }
        let key = generation_cache_key(principal, id, ingress);
        // 共享窗口只计句柄与去重后的 item 分配；超预算历史仍正常返回。
        let bytes = std::mem::size_of::<CachedCatalog>().saturating_add(match &catalog {
            Ok(items) => shared_window_bytes(&[items.as_slice()]),
            Err(error) => error.len(),
        });
        if !self
            .runtime_cache
            .can_admit::<CachedCatalog>("generation.catalog", &key, bytes)
        {
            return;
        }
        let entry = Arc::new(CachedCatalog {
            catalog,
            expires_at,
        });
        self.runtime_cache
            .put("generation.catalog", &key, entry, bytes, ttl)
            .await;
    }

    #[cfg(test)]
    pub(super) fn preserves_upstream_response(
        original: &AiResponse,
        candidate: &AiResponse,
    ) -> bool {
        items_equal(&original.items, &candidate.items)
    }

    pub(super) fn has_sql_turn_chain(&self) -> bool {
        self.sql_turn_chain.is_some()
    }

    #[cfg(test)]
    pub(crate) async fn save(
        &self,
        mut commit: GenerationChainCommit<'_>,
    ) -> Result<(), TurnCommitError> {
        let projected =
            project_client_commit(commit.parent, commit.request_delta, &commit.response)?;
        let request = commit.effective_request.unwrap_or(commit.request_delta);
        commit.effective_state.context_fingerprint = history_context_fingerprint(&request.items);
        commit.effective_state.context_messages = request.items.len();
        commit.effective_state.append_output(&commit.response);
        self.save_projected(commit, projected, None).await
    }

    /// Persist a staged generation with the client projection captured at
    /// stage time, so the parent window, delta items and projected output are
    /// not cloned or re-projected a second time.
    #[cfg(test)]
    pub(super) async fn save_projected(
        &self,
        commit: GenerationChainCommit<'_>,
        projected_client: ProjectedClientCommit,
        inline_atomic_checkpoint: Option<crate::turn_chain::InlineAtomicCheckpoint>,
    ) -> Result<(), TurnCommitError> {
        self.save_projected_with_prefix(commit, projected_client, inline_atomic_checkpoint, None)
            .await
    }

    pub(super) async fn save_projected_with_prefix(
        &self,
        commit: GenerationChainCommit<'_>,
        projected_client: ProjectedClientCommit,
        inline_atomic_checkpoint: Option<crate::turn_chain::InlineAtomicCheckpoint>,
        verified: Option<&VerifiedParentPrefix>,
    ) -> Result<(), TurnCommitError> {
        let GenerationChainCommit {
            principal,
            id,
            parent,
            request_delta,
            effective_request,
            response,
            upstream_response_id,
            mut effective_state,
            marker_references,
            redaction_references,
        } = commit;
        let mut response = response;
        let mut effective_request = Cow::Borrowed(effective_request.unwrap_or(request_delta));
        let fresh_states = &parent.fresh_inline_states;
        let inline_boundary =
            stravia_protocol_codec::codec::open_responses::inline_compaction_boundary;
        let mut effective_inline = false;
        // Hidden rounds also appear in the projected response. Prefer their real
        // position in the effective request so completed platform work survives.
        if let Some(output_start) = inline_boundary(&response.items, fresh_states) {
            let state = std::slice::from_ref(&response.items[output_start]);
            if let Some(input_start) = inline_boundary(&effective_request.items, state) {
                effective_request.to_mut().items.drain(..input_start);
                response.items.drain(..=output_start);
            } else {
                effective_request.to_mut().items.clear();
                response.items.drain(..output_start);
            }
            effective_inline = true;
        } else if let Some(input_start) = inline_boundary(&effective_request.items, fresh_states) {
            effective_request.to_mut().items.drain(..input_start);
            effective_inline = true;
        }
        // 普通提交保留 stage 捕获的提供方语义；只有压缩改变窗口边界时才重新计算。
        if effective_inline {
            effective_state.context_fingerprint =
                history_context_fingerprint(&effective_request.items);
            effective_state.context_messages = effective_request.items.len();
            effective_state.append_output(&response);
        }
        if !effective_inline
            && let Some(proof) =
                effective_request
                    .meta
                    .redaction
                    .provider_proof()
                    .map_err(|_| {
                        TurnCommitError::Storage(
                            "reversible redaction semantic proof unavailable".into(),
                        )
                    })?
        {
            effective_state.context_fingerprint =
                stravia_runtime_contract::protocol::ir::canonical::hash_hex(&proof.context_hash);
            effective_state.context_messages = proof.context_messages;
            effective_state.canonical_controls_fingerprint = proof.controls_fingerprint;
        }
        let ProjectedClientCommit {
            client_instructions,
            client_delta_items,
            client_items,
            client_output,
            client_history_end,
            replace_client_history,
            client_history,
            client_item_units,
        } = projected_client;
        // Persist the effective request's items as a borrowed slice: serde
        // copies them into the payload once, without freezing a second copy.
        let effective_history_mutation = if effective_inline || parent.replace_effective_history {
            EffectiveHistoryMutation::Replace {
                items: HistoryItems::borrowed(&effective_request.items),
            }
        } else if effective_request
            .items
            .get(..parent.parent_effective_items.len())
            .is_some_and(|prefix| {
                verified.is_some_and(|proof| {
                    Arc::ptr_eq(&proof.effective_parent, &parent.parent_effective_items)
                        && proof
                            .effective
                            .as_ref()
                            .is_some_and(|view| view.matches(&effective_request))
                }) || items_equal(prefix, &parent.parent_effective_items)
            })
        {
            EffectiveHistoryMutation::Append {
                items: HistoryItems::borrowed(
                    &effective_request.items[parent.parent_effective_items.len()..],
                ),
            }
        } else {
            EffectiveHistoryMutation::Replace {
                items: HistoryItems::borrowed(&effective_request.items),
            }
        };
        let item_count = u32::try_from(client_item_units)
            .map_err(|error| TurnCommitError::Storage(error.to_string()))?;
        let reusable_prefix = Some(ReusablePrefixMetadata {
            namespace: client_history.reusable_namespace(),
            fingerprint: client_history
                .session_fingerprint
                .clone()
                .unwrap_or_else(|| client_history.context_fingerprint.clone()),
            item_count,
            completed_at: chrono::Utc::now().timestamp_millis(),
            projection: Some(client_history.reusable_projection()),
        });
        let effective_system = effective_request.instructions.clone();
        let trusted_media_turn_ids = response.trusted_media_turn_ids.clone();
        let client_history_mutation =
            replace_client_history.then(|| EffectiveHistoryMutation::Replace {
                items: HistoryItems::shared(&client_items[..client_history_end]),
            });
        let atomic_checkpoint_id = effective_state.atomic_checkpoint_id.clone();
        let payload = serde_json::to_value(PersistedResponseNode {
            client_delta: RequestDelta {
                messages: Cow::Borrowed(&client_delta_items),
                system: client_instructions,
            },
            client_output: Some(client_output),
            client_history_mutation,
            compaction_record_ids: parent.compaction_record_ids.clone(),
            effective_history_mutation: Some(effective_history_mutation),
            effective_system,
            client_history: Some(client_history),
            effective_output: FrozenResponse::new(response),
            trusted_media_turn_ids,
            upstream_response_id,
            effective_state,
            effective_request: Some(EffectiveRequestConfig::from_request(&effective_request)),
        })
        .map_err(|error| TurnCommitError::Storage(error.to_string()))?;
        // The payload owns its serialized copies; release the borrowed windows
        // before awaiting storage so a large projection is not retained.
        drop(client_items);
        drop(client_delta_items);
        drop(effective_request);
        let turn_commit = TurnCommit {
            id: TurnNodeId::new(id),
            kind: TurnNodeKind::Response,
            parent_id: parent.parent_id.as_deref().map(TurnNodeId::new),
            principal: principal.clone(),
            payload_version: RESPONSE_PAYLOAD_VERSION,
            payload,
            marker_references,
            redaction_references,
            compaction_record_ids: parent.compaction_record_ids.clone(),
            atomic_checkpoint_id,
            reusable_prefix,
        };
        // 仅 SQL 实现保证头节点从本次提交起计时。以提交前时间为下界，
        // 用与冷读相同的投影重放单节点，不让尚未提交的结果对外可见。
        let principal_key = principal.continuation_key();
        let head = turn_commit.id.clone();
        let parent_id = turn_commit.parent_id.clone();
        let cached = parent_id
            .as_ref()
            .and_then(|id| self.peek_generation(&principal_key, id));
        let warm = if self.sql_turn_chain.is_some()
            && self.runtime_cache.is_local()
            && (parent_id.is_none() || cached.is_some())
        {
            let days = self.retention.days();
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(u64::from(days) * 86400);
            let node = stravia_runtime_contract::turn_chain::TurnNode {
                id: head.clone(),
                kind: TurnNodeKind::Response,
                parent_id: parent_id.clone(),
                payload_version: RESPONSE_PAYLOAD_VERSION,
                payload: turn_commit.payload.clone(),
            };
            Some(materialize_replay_nodes(
                vec![node],
                cached.as_deref(),
                deadline,
                days,
            ))
        } else {
            None
        };
        let generation = warm
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|value| crate::turn_chain::content::GenerationWrite {
                parent: cached.as_ref().map(|p| Arc::clone(&p.memo)),
                head: Arc::clone(&value.memo),
            });
        drop(cached);
        if let Some(sql_turn_chain) = self.sql_turn_chain.as_ref() {
            sql_turn_chain
                .commit_with_atomic_checkpoint(turn_commit, inline_atomic_checkpoint, generation)
                .await?;
        } else {
            self.turn_chain.commit(turn_commit).await?;
        }
        match warm {
            Some(Ok(value)) => {
                // 线性续接只驻留最新完整窗口。父键在分叉时仍可从不可变增量恢复，
                // 不能把已逐出的父项假定为仍在支付共享前缀的预算。
                if let Some(parent_id) = parent_id {
                    let key = generation_cache_key(&principal_key, &parent_id, None);
                    self.runtime_cache
                        .remove("generation.materialized", &key)
                        .await;
                }
                self.materialization_cache_insert(principal_key, head, Arc::new(value))
                    .await;
            }
            Some(Err(error)) => {
                tracing::warn!(%error, "generation cache replay failed after commit")
            }
            None => {}
        }
        Ok(())
    }
}
