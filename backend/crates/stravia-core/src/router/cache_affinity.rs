use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use super::selector::ConversationIdentity;
use crate::runtime_cache::RuntimeCache;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::{AiRequest, CanonicalPrefixView, Role};

const AFFINITY_CACHE_DOMAIN: &str = "affinity";
pub(super) const AFFINITY_TTL: Duration = Duration::from_secs(1_800);
const CACHE_AFFINITY_KEY_PREFIX: &str = "v2:affinity";
const CONVERSATION_AFFINITY_KEY_PREFIX: &str = "v2:conversation_affinity";
const DEFAULT_CACHE_AFFINITY_CAPACITY: usize = 1_024;
/// 单桶字节预算上限：避免多条重度会话撑爆 `RuntimeCache` 的 `Affinity` 类别份额
/// 或在 Redis 模式下触发 100ms 写超时。
const DEFAULT_MAX_BUCKET_BYTES: usize = 512 * 1024;
const PUBLICATION_TIMEOUT: Duration = Duration::from_millis(100);

/// 统一路由亲和存储：同时承载前缀缓存亲和（`v2:affinity`）与会话亲和
/// （`v2:conversation_affinity`），共享 `RuntimeCache` `"affinity"` 域、
/// 30 分钟 TTL 与 100ms fail-open 发布超时。
#[derive(Clone)]
pub(crate) struct RouteAffinityStore {
    runtime_cache: RuntimeCache,
    mutation: Arc<Mutex<()>>,
    capacity: usize,
    max_bucket_bytes: usize,
}

#[derive(serde::Serialize)]
struct CacheAffinityNamespace {
    principal: String,
    route_id: String,
    controls: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
struct ConversationAffinityKey<'a> {
    principal: &'a str,
    route_id: &'a str,
    identity: &'a ConversationIdentity,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CacheAffinityRecord {
    item_hashes: Vec<[u8; 32]>,
    target_key: String,
}

/// 路由前缀缓存亲和匹配结果（零额外哈希直接回传给 `PrefixDiagnostics` Layer 1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheAffinityMatch {
    pub(crate) target_key: String,
    pub(crate) matched_prefix_units: usize,
    /// 与缓存记录之间的首个分叉 `AiItem` 下标；完全一致时为 `None`。
    pub(crate) divergence_item_index: Option<usize>,
}

#[cfg(test)]
impl Default for RouteAffinityStore {
    fn default() -> Self {
        Self::new(RuntimeCache::tinyufo(1024 * 1024))
    }
}

impl RouteAffinityStore {
    pub(crate) fn new(runtime_cache: RuntimeCache) -> Self {
        crate::content_store::install_native_sha256();
        Self {
            runtime_cache,
            mutation: Arc::new(Mutex::new(())),
            capacity: DEFAULT_CACHE_AFFINITY_CAPACITY,
            max_bucket_bytes: DEFAULT_MAX_BUCKET_BYTES,
        }
    }

    #[cfg(test)]
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    #[cfg(test)]
    fn with_max_bucket_bytes(max_bucket_bytes: usize) -> Self {
        Self {
            max_bucket_bytes,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) async fn preferred_target(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) -> Option<String> {
        self.preferred_target_match(principal, route_id, prefix)
            .await
            .map(|matched| matched.target_key)
    }

    pub(crate) async fn preferred_target_match(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) -> Option<CacheAffinityMatch> {
        if prefix.item_count() == 0 {
            return None;
        }
        let key = self.namespace_key(principal, route_id, prefix);
        let records = self
            .runtime_cache
            .get::<VecDeque<CacheAffinityRecord>>(AFFINITY_CACHE_DOMAIN, &key)
            .await?;
        if records.is_empty() {
            return None;
        }
        // 公共系统提示本身不构成会话前缀；匹配长度以 canonical unit 而非消息数计。
        let leading_control_units = prefix.leading_control_units();
        let mut best: Option<(usize, &CacheAffinityRecord)> = None;
        for record in records.iter().rev() {
            let matched_items = prefix.longest_common_units(&record.item_hashes);
            if matched_items > leading_control_units
                && best
                    .as_ref()
                    .is_none_or(|(best_items, _)| matched_items > *best_items)
            {
                best = Some((matched_items, record));
            }
        }
        let (matched_prefix_units, record) = best?;
        let divergence_item_index = if matched_prefix_units == prefix.total_units()
            && matched_prefix_units == record.item_hashes.len()
        {
            None
        } else {
            Some(prefix.item_index_for_unit(matched_prefix_units))
        };
        Some(CacheAffinityMatch {
            target_key: record.target_key.clone(),
            matched_prefix_units,
            divergence_item_index,
        })
    }

    pub(crate) async fn record_success(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
        target_key: &str,
    ) {
        if self.capacity == 0 || self.max_bucket_bytes == 0 || !has_follow_up(prefix.request()) {
            return;
        }
        let mut item_hashes = prefix.item_hashes().to_vec();
        if item_hashes.is_empty() {
            return;
        }
        item_hashes.shrink_to_fit();
        let key = self.namespace_key(principal, route_id, prefix);
        let record = CacheAffinityRecord {
            item_hashes,
            target_key: target_key.to_owned(),
        };
        let incoming_bytes = record_estimated_bytes(&record);
        let base_bytes = std::mem::size_of::<VecDeque<CacheAffinityRecord>>();
        if base_bytes.saturating_add(incoming_bytes) > self.max_bucket_bytes {
            return;
        }
        // 所有 clone 共用 RMW 门；等待锁和 Redis 读写共用可选发布的总 deadline。
        // 超时直接放弃，不让已完成推理的 reservation/Observation 无限排队。
        let publication = async {
            let _guard = self.mutation.lock().await;
            let mut records = self
                .runtime_cache
                .get::<VecDeque<CacheAffinityRecord>>(AFFINITY_CACHE_DOMAIN, &key)
                .await
                .map(|records| records.as_ref().clone())
                .unwrap_or_default();
            // 新记录位于队尾且比旧记录更新：任意被 `record.item_hashes` 前缀严格覆盖的旧记录
            // 在最长公共前缀匹配下都完全被 `record` 支配，淘汰后可将线性对话存储从 O(T^2) 降为 O(T)。
            records.retain(|existing| !record.item_hashes.starts_with(&existing.item_hashes));
            let mut records_bytes: usize = records.iter().map(record_estimated_bytes).sum();
            while !records.is_empty()
                && (records.len() >= self.capacity
                    || base_bytes
                        .saturating_add(records_bytes)
                        .saturating_add(incoming_bytes)
                        > self.max_bucket_bytes)
            {
                if let Some(evicted) = records.pop_front() {
                    records_bytes = records_bytes.saturating_sub(record_estimated_bytes(&evicted));
                }
            }
            records.push_back(record);
            records.shrink_to_fit();
            let estimated_bytes = bucket_estimated_bytes(&records);
            self.runtime_cache
                .put(
                    AFFINITY_CACHE_DOMAIN,
                    &key,
                    Arc::new(records),
                    estimated_bytes,
                    AFFINITY_TTL,
                )
                .await;
        };
        if tokio::time::timeout(PUBLICATION_TIMEOUT, publication)
            .await
            .is_err()
        {
            tracing::warn!("Cache affinity publication timed out; optional preference skipped");
        }
    }

    /// 异步读取托管在共享 `RuntimeCache` 中的会话亲和目标（兼容本地 TinyUFO 与远端 Redis，fail-open）。
    pub(crate) async fn conversation_target(
        &self,
        principal: &str,
        route_id: &str,
        identity: &ConversationIdentity,
    ) -> Option<String> {
        let key = conversation_affinity_cache_key(principal, route_id, identity);
        self.runtime_cache
            .get::<String>(AFFINITY_CACHE_DOMAIN, &key)
            .await
            .map(|target| target.as_ref().clone())
    }

    /// 同步读取本地内存层已有会话亲和目标，不阻塞 Tokio 线程也不发起远端 Redis 往返。
    pub(crate) fn conversation_target_local(
        &self,
        principal: &str,
        route_id: &str,
        identity: &ConversationIdentity,
    ) -> Option<String> {
        let key = conversation_affinity_cache_key(principal, route_id, identity);
        self.runtime_cache
            .get_local::<String>(AFFINITY_CACHE_DOMAIN, &key)
            .map(|target| target.as_ref().clone())
    }

    /// 记录会话亲和目标，使用 30 分钟 TTL 与 100ms fail-open 超时。
    pub(crate) async fn record_conversation_target(
        &self,
        principal: &str,
        route_id: &str,
        identity: &ConversationIdentity,
        target_key: &str,
    ) {
        let key = conversation_affinity_cache_key(principal, route_id, identity);
        let value = Arc::new(target_key.to_owned());
        let estimated_bytes = std::mem::size_of::<String>() + value.capacity();
        if tokio::time::timeout(
            PUBLICATION_TIMEOUT,
            self.runtime_cache.put(
                AFFINITY_CACHE_DOMAIN,
                &key,
                value,
                estimated_bytes,
                AFFINITY_TTL,
            ),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                "Conversation affinity publication timed out; optional preference skipped"
            );
        }
    }

    fn namespace_key(
        &self,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) -> String {
        // Fixed field types cannot fail serialization. Only identities and
        // canonical control hashes are retained, never prompt text.
        format!(
            "{CACHE_AFFINITY_KEY_PREFIX}:{}",
            serde_json::to_string(&namespace(principal, route_id, prefix))
                .expect("cache affinity namespace serialization")
        )
    }
}

fn conversation_affinity_cache_key(
    principal: &str,
    route_id: &str,
    identity: &ConversationIdentity,
) -> String {
    // 仅序列化确定性隔离维度（主体、路由与对话标识），不含请求正文。
    format!(
        "{CONVERSATION_AFFINITY_KEY_PREFIX}:{}",
        serde_json::to_string(&ConversationAffinityKey {
            principal,
            route_id,
            identity,
        })
        .expect("conversation affinity key serialization")
    )
}

fn has_follow_up(request: &AiRequest) -> bool {
    let mut items = request.items.iter().filter(|item| {
        !stravia_protocol_codec::ir_semantics::item_kind(item)
            .semantics()
            .standalone
    });
    items.any(|item| item.role == Role::Assistant)
        && items.any(|item| matches!(item.role, Role::User | Role::Tool))
}

fn record_estimated_bytes(record: &CacheAffinityRecord) -> usize {
    std::mem::size_of::<CacheAffinityRecord>()
        + record.item_hashes.capacity() * std::mem::size_of::<[u8; 32]>()
        + record.target_key.capacity()
}

fn bucket_estimated_bytes(records: &VecDeque<CacheAffinityRecord>) -> usize {
    std::mem::size_of::<VecDeque<CacheAffinityRecord>>()
        + records.capacity() * std::mem::size_of::<CacheAffinityRecord>()
        + records
            .iter()
            .map(|record| {
                record.item_hashes.capacity() * std::mem::size_of::<[u8; 32]>()
                    + record.target_key.capacity()
            })
            .sum::<usize>()
}

fn namespace(
    principal: &Principal,
    route_id: &str,
    prefix: &CanonicalPrefixView,
) -> CacheAffinityNamespace {
    CacheAffinityNamespace {
        principal: principal.continuation_key(),
        route_id: route_id.to_owned(),
        controls: prefix.controls_hash(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ir::AiItem;

    use stravia_runtime_contract::protocol::ir::ContentBlock;
    use stravia_runtime_contract::protocol::ir::MessageContent;
    use stravia_runtime_contract::protocol::ir::ToolCall;

    fn request(items: &[&str]) -> AiRequest {
        AiRequest::new(
            "route-model",
            items
                .iter()
                .enumerate()
                .map(|(i, item)| AiItem {
                    role: if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content: MessageContent::Text(std::sync::Arc::new((*item).into())),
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

    #[test]
    fn agent_message_is_neither_an_assistant_reply_nor_new_user_input() {
        use stravia_runtime_contract::protocol::ir::{AgentMessageBlock, AgentMessagePart};

        for index in [1, 2] {
            let mut history = request(&["question", "reply", "more"]);
            history.items[index].content =
                MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                    AgentMessageBlock {
                        id: None,
                        author: None,
                        recipient: None,
                        content: vec![AgentMessagePart::Text("agent note".into())],
                    },
                ))]);
            assert!(!has_follow_up(&history), "agent message at {index}");
        }
    }

    #[tokio::test]
    async fn only_records_success_after_an_assistant_reply_and_new_input() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let mut consecutive_inputs = request(&["question", "detail"]);
        consecutive_inputs.items[1].role = Role::User;
        for history in [
            request(&["question"]),
            consecutive_inputs,
            request(&["question", "reply"]),
        ] {
            let view = prefix(&history);
            index.record_success(&owner, "route", &view, "first").await;
            assert_eq!(index.preferred_target(&owner, "route", &view).await, None);
        }
        let history = prefix(&request(&["question", "reply", "more"]));
        index
            .record_success(&owner, "route", &history, "second")
            .await;
        assert_eq!(
            index
                .preferred_target(&owner, "route", &history)
                .await
                .as_deref(),
            Some("second")
        );
    }

    #[tokio::test]
    async fn shared_control_prefix_requires_a_matching_input() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        for roles in [vec![Role::System], vec![Role::System, Role::Developer]] {
            let mut history = request(&["question", "reply", "next"]);
            for role in roles.into_iter().rev() {
                let mut control = AiItem::output_text("shared instructions");
                control.role = role;
                history.items.insert(0, control);
            }
            index
                .record_success(&owner, "route", &prefix(&history), "cached")
                .await;
            history.items.truncate(history.items.len() - 2);
            assert_eq!(
                index
                    .preferred_target(&owner, "route", &prefix(&history))
                    .await
                    .as_deref(),
                Some("cached")
            );
            history.items.last_mut().unwrap().content =
                MessageContent::Text(Arc::new("another question".into()));
            assert_eq!(
                index
                    .preferred_target(&owner, "route", &prefix(&history))
                    .await,
                None
            );
        }
    }

    #[tokio::test]
    async fn developer_instructions_do_not_start_or_break_a_follow_up() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let mut history = request(&["question", "reply", "instructions"]);
        history.items[2].role = Role::Developer;
        index
            .record_success(&owner, "route", &prefix(&history), "first")
            .await;
        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&history))
                .await,
            None
        );
        history.items.push(history.items[0].clone());
        let follow_up = prefix(&history);
        index
            .record_success(&owner, "route", &follow_up, "second")
            .await;
        assert_eq!(
            index
                .preferred_target(&owner, "route", &follow_up)
                .await
                .as_deref(),
            Some("second")
        );
    }

    #[tokio::test]
    async fn assistant_control_and_extension_items_are_not_replies() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let mut trigger = AiItem::output_text("");
        trigger.content = MessageContent::Blocks(vec![ContentBlock::CompactionTrigger {}]);
        for control in [
            trigger,
            AiItem::unknown(serde_json::json!({"type": "stravia:agent_result"})),
        ] {
            let mut history = request(&["question"]);
            history.items.insert(0, control);
            let view = prefix(&history);
            index.record_success(&owner, "route", &view, "first").await;
            assert_eq!(index.preferred_target(&owner, "route", &view).await, None);
        }
    }

    #[tokio::test]
    async fn tool_result_starts_a_new_model_turn() {
        let owner = Principal::new("owner");
        let mut history = request(&["question"]);
        history.items.push(AiItem::function_call(ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            format: Default::default(),
        }));
        history.items.push(AiItem::function_call_output(
            "call_1",
            serde_json::json!(42),
        ));
        // Anthropic 的 tool_result 位于 user 消息内，不能依赖独立的 Tool 角色。
        for role in [Role::Tool, Role::User] {
            let index = RouteAffinityStore::default();
            let result = history.items.last_mut().unwrap();
            result.role = role;
            if result.role == Role::User {
                result.tool_call_id = None;
            }
            let view = prefix(&history);
            index.record_success(&owner, "route", &view, "tool").await;
            assert_eq!(
                index
                    .preferred_target(&owner, "route", &view)
                    .await
                    .as_deref(),
                Some("tool")
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writes_refresh_the_whole_bucket_for_thirty_minutes_but_reads_do_not() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let first = prefix(&request(&["first", "reply", "more"]));
        let second = prefix(&request(&["second", "reply", "more"]));
        index.record_success(&owner, "route", &first, "a").await;
        tokio::time::advance(Duration::from_secs(900)).await;
        index.record_success(&owner, "route", &second, "b").await;
        tokio::time::advance(Duration::from_secs(1_799)).await;
        assert_eq!(
            index
                .preferred_target(&owner, "route", &first)
                .await
                .as_deref(),
            Some("a")
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(index.preferred_target(&owner, "route", &first).await, None);
        assert_eq!(index.preferred_target(&owner, "route", &second).await, None);
    }

    #[tokio::test]
    async fn longest_exact_prefix_prefers_the_target_that_processed_it() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        index
            .record_success(
                &owner,
                "route",
                &prefix(&request(&["a", "b", "older"])),
                "provider:older",
            )
            .await;
        index
            .record_success(
                &owner,
                "route",
                &prefix(&request(&["a", "b", "c", "newer"])),
                "provider:newer",
            )
            .await;

        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&request(&["a", "b", "c", "next"])))
                .await,
            Some("provider:newer".into())
        );
    }

    #[tokio::test]
    async fn anthropic_output_and_responses_replay_share_cache_affinity() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let question = AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new("question".into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let anthropic_output = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "summaryreasoning".into(),
                    signature: Some("opaque".into()),
                },
                ContentBlock::Text {
                    text: "answer".to_owned().into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "lookup".into(),
                    input: serde_json::json!({"value": 1}),
                    cache_control: None,
                },
            ]),
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        };
        let recorded = AiRequest::new(
            "route-model",
            vec![
                question.clone(),
                anthropic_output,
                AiItem {
                    role: Role::User,
                    content: MessageContent::Text("recorded turn".to_owned().into()),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
            ],
        );
        index
            .record_success(&owner, "route", &prefix(&recorded), "provider:shared")
            .await;

        let replay = AiRequest::new(
            "route-model",
            vec![
                question,
                AiItem::reasoning(
                    vec!["summary".into()],
                    vec!["reasoning".into()],
                    Some("opaque".into()),
                ),
                AiItem::output_text("answer"),
                AiItem::function_call(ToolCall {
                    id: "call_1".into(),
                    name: "lookup".into(),
                    arguments: "{\"value\":1}".into(),
                    format: Default::default(),
                }),
                AiItem {
                    role: Role::User,
                    content: MessageContent::Text("next turn".to_owned().into()),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                },
            ],
        );

        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&replay))
                .await,
            Some("provider:shared".into())
        );
    }

    #[tokio::test]
    async fn isolates_principal_route_and_cache_controls() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("owner");
        let other = Principal::new("other");
        let request = request(&["same", "prefix", "next"]);
        let view = prefix(&request);
        index
            .record_success(&owner, "route", &view, "provider:eligible")
            .await;
        assert_eq!(
            index.preferred_target(&owner, "route", &view).await,
            Some("provider:eligible".into())
        );
        assert_eq!(index.preferred_target(&other, "route", &view).await, None);
        assert_eq!(
            index.preferred_target(&owner, "other-route", &view).await,
            None
        );

        let mut different_generation_controls = request.clone();
        different_generation_controls.generation.temperature = Some(0.2);
        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&different_generation_controls))
                .await,
            Some("provider:eligible".into())
        );

        let mut different_sampling_controls = request.clone();
        different_sampling_controls.parameters.top_k = Some(8);
        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&different_sampling_controls))
                .await,
            Some("provider:eligible".into())
        );

        let mut different_cache_controls = request.clone();
        different_cache_controls.parameters.cache.key = Some("other-cache-key".into());
        assert_eq!(
            index
                .preferred_target(&owner, "route", &prefix(&different_cache_controls))
                .await,
            None
        );
    }

    #[tokio::test]
    async fn clones_share_recent_success_and_runtime_cache_removal_is_a_miss() {
        let runtime_cache = RuntimeCache::tinyufo(1024 * 1024);
        let index = RouteAffinityStore::new(runtime_cache.clone());
        let cloned = index.clone();
        let owner = Principal::new("owner");
        let history = prefix(&request(&["shared", "history", "next"]));
        index
            .record_success(&owner, "route", &history, "provider:older")
            .await;
        cloned
            .record_success(&owner, "route", &history, "provider:newer")
            .await;
        assert_eq!(
            index.preferred_target(&owner, "route", &history).await,
            Some("provider:newer".into()),
        );

        // Removing the shared entry must not expose a private retained copy.
        runtime_cache
            .remove("affinity", &index.namespace_key(&owner, "route", &history))
            .await;
        assert_eq!(
            cloned.preferred_target(&owner, "route", &history).await,
            None
        );
        assert_eq!(
            index.preferred_target(&owner, "route", &history).await,
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_mutation_gate_skips_optional_preference_within_publication_deadline() {
        let index = RouteAffinityStore::default();
        let guard = index.mutation.lock().await;
        let publisher = index.clone();
        let publication = tokio::spawn(async move {
            publisher
                .record_success(
                    &Principal::new("owner"),
                    "route",
                    &prefix(&request(&["history", "reply", "next"])),
                    "provider:eligible",
                )
                .await;
        });
        tokio::task::yield_now().await;
        tokio::time::advance(PUBLICATION_TIMEOUT - Duration::from_millis(1)).await;
        assert!(!publication.is_finished());
        tokio::time::advance(Duration::from_millis(1)).await;
        publication.await.unwrap();
        drop(guard);
        assert_eq!(
            index
                .preferred_target(
                    &Principal::new("owner"),
                    "route",
                    &prefix(&request(&["history", "reply", "next"]))
                )
                .await,
            None
        );
    }

    #[tokio::test]
    async fn eviction_only_removes_an_affinity_preference() {
        let index = RouteAffinityStore::with_capacity(1);
        let owner = Principal::new("owner");
        let first = prefix(&request(&["first", "reply", "next"]));
        let second = prefix(&request(&["second", "reply", "next"]));
        index
            .record_success(&owner, "route", &first, "provider:first")
            .await;
        index
            .record_success(&owner, "route", &second, "provider:second")
            .await;

        assert_eq!(index.preferred_target(&owner, "route", &first).await, None);
        assert_eq!(
            index.preferred_target(&owner, "route", &second).await,
            Some("provider:second".into())
        );
    }

    #[tokio::test]
    async fn linear_turns_collapse_superseded_prefixes_to_single_entry() {
        let runtime_cache = RuntimeCache::tinyufo(1024 * 1024);
        let index = RouteAffinityStore::new(runtime_cache.clone());
        let owner = Principal::new("owner");

        let mut turns: Vec<String> = Vec::new();
        for i in 0..40usize {
            turns.push(format!("turn-{i}"));
            let refs: Vec<&str> = turns.iter().map(String::as_str).collect();
            index
                .record_success(
                    &owner,
                    "route",
                    &prefix(&request(&refs)),
                    "provider:primary",
                )
                .await;
        }

        let probe_refs: Vec<&str> = turns.iter().map(String::as_str).collect();
        let key = index.namespace_key(&owner, "route", &prefix(&request(&probe_refs)));
        let bucket = runtime_cache
            .get::<VecDeque<CacheAffinityRecord>>("affinity", &key)
            .await
            .expect("bucket must exist");
        assert_eq!(bucket.len(), 1);
        assert_eq!(bucket[0].item_hashes.len(), 40);

        // 对早期分支续接仍命中同一最长公共前缀目标。
        assert_eq!(
            index
                .preferred_target(
                    &owner,
                    "route",
                    &prefix(&request(&["turn-0", "turn-1", "fork"]))
                )
                .await,
            Some("provider:primary".into())
        );

        // 另一目标若在更长超前缀成功，旧前缀被新记录支配并覆盖。
        turns.push("turn-40".into());
        let extended_refs: Vec<&str> = turns.iter().map(String::as_str).collect();
        index
            .record_success(
                &owner,
                "route",
                &prefix(&request(&extended_refs)),
                "provider:secondary",
            )
            .await;
        let bucket = runtime_cache
            .get::<VecDeque<CacheAffinityRecord>>("affinity", &key)
            .await
            .expect("bucket must exist");
        assert_eq!(bucket.len(), 1);
        assert_eq!(
            index
                .preferred_target(
                    &owner,
                    "route",
                    &prefix(&request(&["turn-0", "turn-1", "fork"]))
                )
                .await,
            Some("provider:secondary".into())
        );
    }

    #[tokio::test]
    async fn bucket_byte_budget_evicts_oldest_without_dropping_bucket() {
        let owner = Principal::new("owner");
        let make_req = |tag: &str| {
            let items: Vec<String> = (0..10).map(|i| format!("{tag}-item-{i}")).collect();
            let refs: Vec<&str> = items.iter().map(String::as_str).collect();
            prefix(&request(&refs))
        };
        let r1 = make_req("s1");
        let r2 = make_req("s2");
        let r3 = make_req("s3");
        // 预算只够容纳约 2 条 10-item 记录（每条 ~400 B）。
        let index = RouteAffinityStore::with_max_bucket_bytes(1024);

        index
            .record_success(&owner, "route", &r1, "provider:1")
            .await;
        index
            .record_success(&owner, "route", &r2, "provider:2")
            .await;
        index
            .record_success(&owner, "route", &r3, "provider:3")
            .await;

        assert_eq!(index.preferred_target(&owner, "route", &r1).await, None);
        assert_eq!(
            index.preferred_target(&owner, "route", &r2).await,
            Some("provider:2".into())
        );
        assert_eq!(
            index.preferred_target(&owner, "route", &r3).await,
            Some("provider:3".into())
        );
    }

    #[tokio::test]
    async fn separate_instances_sharing_runtime_cache_hit_and_isolate_dimensions() {
        let shared_cache = RuntimeCache::tinyufo(1024 * 1024);
        let writer = RouteAffinityStore::new(shared_cache.clone());
        let reader = RouteAffinityStore::new(shared_cache);
        let owner = Principal::new("owner");
        let other_owner = Principal::new("other-owner");
        let history = request(&["shared", "reply", "next"]);
        let history_view = prefix(&history);

        writer
            .record_success(&owner, "route-a", &history_view, "provider:shared")
            .await;

        assert_eq!(
            reader
                .preferred_target(&owner, "route-a", &history_view)
                .await,
            Some("provider:shared".into())
        );
        assert_eq!(
            reader
                .preferred_target(&other_owner, "route-a", &history_view)
                .await,
            None
        );
        assert_eq!(
            reader
                .preferred_target(&owner, "route-b", &history_view)
                .await,
            None
        );
        let mut different_controls = history.clone();
        different_controls.parameters.cache.key = Some("different-key".into());
        assert_eq!(
            reader
                .preferred_target(&owner, "route-a", &prefix(&different_controls))
                .await,
            None
        );
    }

    #[tokio::test]
    async fn conversation_affinity_uses_shared_affinity_domain_and_prefix() {
        let runtime_cache = RuntimeCache::tinyufo(1024 * 1024);
        let store = RouteAffinityStore::new(runtime_cache.clone());
        let identity = ConversationIdentity::PromptCacheKey("conv-1".into());
        store
            .record_conversation_target("owner", "route-a", &identity, "provider:conv")
            .await;

        assert_eq!(
            store
                .conversation_target("owner", "route-a", &identity)
                .await
                .as_deref(),
            Some("provider:conv")
        );
        assert_eq!(
            store
                .conversation_target_local("owner", "route-a", &identity)
                .as_deref(),
            Some("provider:conv")
        );
        let raw_key = conversation_affinity_cache_key("owner", "route-a", &identity);
        assert!(raw_key.starts_with("v2:conversation_affinity:"));
        assert_eq!(
            runtime_cache
                .get::<String>(AFFINITY_CACHE_DOMAIN, &raw_key)
                .await
                .as_deref()
                .map(String::as_str),
            Some("provider:conv")
        );
    }

    #[tokio::test]
    async fn preferred_target_match_reports_matched_units_and_divergence_item_index() {
        let index = RouteAffinityStore::default();
        let owner = Principal::new("match-owner");
        let base = prefix(&request(&["u1", "a1", "u2"]));
        index
            .record_success(&owner, "route-a", &base, "provider:a")
            .await;

        // 1. 后续追加一轮：前 3 项完全匹配，首个分叉在 item 3。
        let extended = prefix(&request(&["u1", "a1", "u2", "a2", "u3"]));
        let matched = index
            .preferred_target_match(&owner, "route-a", &extended)
            .await
            .expect("prefix match");
        assert_eq!(
            matched,
            CacheAffinityMatch {
                target_key: "provider:a".into(),
                matched_prefix_units: 3,
                divergence_item_index: Some(3),
            }
        );

        // 2. 完全一致重放：matched_prefix_units == total_units，无分叉（divergence_item_index == None）。
        let exact = index
            .preferred_target_match(&owner, "route-a", &base)
            .await
            .expect("exact match");
        assert_eq!(
            exact,
            CacheAffinityMatch {
                target_key: "provider:a".into(),
                matched_prefix_units: 3,
                divergence_item_index: None,
            }
        );

        // 3. 中间改写第 2 项：匹配前 2 项，分叉在 item 2。
        let edited = prefix(&request(&["u1", "a1", "edited-u2"]));
        let diverged = index
            .preferred_target_match(&owner, "route-a", &edited)
            .await
            .expect("diverged match");
        assert_eq!(
            diverged,
            CacheAffinityMatch {
                target_key: "provider:a".into(),
                matched_prefix_units: 2,
                divergence_item_index: Some(2),
            }
        );
    }
}
