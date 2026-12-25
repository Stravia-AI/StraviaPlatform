use super::*;
use stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
use stravia_runtime_contract::protocol::ir::AiItemAudience;
use stravia_runtime_contract::protocol::ir::AiItemProvenance;
use stravia_runtime_contract::protocol::ir::AiItemStatus;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::ToolCall;

fn principal(id: &str) -> Principal {
    Principal::new(id)
}

fn generation_source() -> GenerationSource {
    GenerationSource::Target(
        stravia_runtime_contract::thinking_provenance::ThinkingSource {
            namespace: "provider:model".into(),
            protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
            actual_model: "model".into(),
            target_id: "provider:model".into(),
            authority: Some("provider:model".into()),
            issued: Vec::new(),
        },
    )
}

async fn generation_store() -> GenerationChainStore {
    GenerationChainStore::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    )
}

async fn generation_chain() -> GenerationChain {
    GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    )
}

fn user_message(text: &str) -> AiItem {
    AiItem {
        role: Role::User,
        content: MessageContent::Text(std::sync::Arc::new(text.into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

fn responses_request(messages: Vec<AiItem>) -> AiRequest {
    let mut request = AiRequest::new("model", messages);
    request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    request
}

fn chat_request(messages: serde_json::Value) -> AiRequest {
    stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPEN_RESPONSES_2026_04_24,
        )
        .expect("registered protocol pair")
        .decode_request(serde_json::json!({
            "model": "model",
            "messages": messages,
        }))
        .expect("valid Chat Completions request")
}

struct ImmediatelyExpiredTurnChainStore {
    inner: crate::turn_chain::SqlTurnChainStore,
    materializations: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl TurnChainStore for ImmediatelyExpiredTurnChainStore {
    async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, stravia_runtime_contract::turn_chain::TurnUnavailable> {
        self.inner.redaction_references(principal, id).await
    }

    async fn materialize(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<
        Vec<stravia_runtime_contract::turn_chain::TurnNode>,
        stravia_runtime_contract::turn_chain::TurnUnavailable,
    > {
        self.inner.materialize(principal, kind, id).await
    }

    async fn materialize_with_expiry(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<
        stravia_runtime_contract::turn_chain::MaterializedTurnChain,
        stravia_runtime_contract::turn_chain::TurnUnavailable,
    > {
        self.materializations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(
            stravia_runtime_contract::turn_chain::MaterializedTurnChain {
                nodes: self.inner.materialize(principal, kind, id).await?,
                expires_at: std::time::Instant::now(),
            },
        )
    }

    async fn commit(
        &self,
        commit: TurnCommit,
    ) -> Result<TurnNodeId, stravia_runtime_contract::turn_chain::TurnCommitError> {
        self.inner.commit(commit).await
    }

    async fn sweep_history(
        &self,
        now: i64,
    ) -> Result<u64, stravia_runtime_contract::turn_chain::TurnUnavailable> {
        self.inner.sweep_history(now).await
    }
}

struct CommitBarrierTurnChainStore {
    inner: crate::turn_chain::SqlTurnChainStore,
    block_next: std::sync::atomic::AtomicBool,
    fail_blocked: std::sync::atomic::AtomicBool,
    force_stale_discovery: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl CommitBarrierTurnChainStore {
    fn new(inner: crate::turn_chain::SqlTurnChainStore) -> Self {
        Self {
            inner,
            block_next: std::sync::atomic::AtomicBool::new(false),
            fail_blocked: std::sync::atomic::AtomicBool::new(false),
            force_stale_discovery: std::sync::atomic::AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }

    fn block_next_commit(&self, fail: bool) {
        self.fail_blocked
            .store(fail, std::sync::atomic::Ordering::Release);
        self.block_next
            .store(true, std::sync::atomic::Ordering::Release);
    }

    async fn wait_until_blocked(&self) {
        self.entered
            .acquire()
            .await
            .expect("commit barrier remains open")
            .forget();
    }

    fn release_commit(&self) {
        self.release.add_permits(1);
    }

    fn force_stale_discovery(&self) {
        self.force_stale_discovery
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn allow_current_discovery(&self) {
        self.force_stale_discovery
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

#[async_trait::async_trait]
impl TurnChainStore for CommitBarrierTurnChainStore {
    async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, stravia_runtime_contract::turn_chain::TurnUnavailable> {
        self.inner.redaction_references(principal, id).await
    }

    async fn materialize(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<
        Vec<stravia_runtime_contract::turn_chain::TurnNode>,
        stravia_runtime_contract::turn_chain::TurnUnavailable,
    > {
        self.inner.materialize(principal, kind, id).await
    }

    async fn materialize_with_expiry(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<
        stravia_runtime_contract::turn_chain::MaterializedTurnChain,
        stravia_runtime_contract::turn_chain::TurnUnavailable,
    > {
        self.inner
            .materialize_with_expiry(principal, kind, id)
            .await
    }

    async fn commit(
        &self,
        commit: TurnCommit,
    ) -> Result<TurnNodeId, stravia_runtime_contract::turn_chain::TurnCommitError> {
        if self
            .block_next
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.entered.add_permits(1);
            self.release
                .acquire()
                .await
                .map_err(|_| {
                    stravia_runtime_contract::turn_chain::TurnCommitError::Storage(
                        "commit barrier closed".into(),
                    )
                })?
                .forget();
            if self
                .fail_blocked
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                return Err(
                    stravia_runtime_contract::turn_chain::TurnCommitError::Storage(
                        "injected commit failure".into(),
                    ),
                );
            }
        }
        self.inner.commit(commit).await
    }

    async fn find_reusable_prefixes(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        query: &ReusablePrefixQuery,
    ) -> Result<
        Vec<stravia_runtime_contract::turn_chain::ReusablePrefixCandidate>,
        stravia_runtime_contract::turn_chain::TurnUnavailable,
    > {
        if self
            .force_stale_discovery
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(Vec::new());
        }
        self.inner
            .find_reusable_prefixes(principal, kind, query)
            .await
    }

    async fn rebuild_prefixes(
        &self,
        namespace_prefix: &str,
        decode: &mut (
                 dyn FnMut(
            stravia_runtime_contract::turn_chain::TurnNode,
            Option<i64>,
        ) -> Result<Option<ReusablePrefixMetadata>, String>
                     + Send
             ),
    ) -> Result<(), stravia_runtime_contract::turn_chain::TurnUnavailable> {
        self.inner.rebuild_prefixes(namespace_prefix, decode).await
    }

    async fn sweep_history(
        &self,
        now: i64,
    ) -> Result<u64, stravia_runtime_contract::turn_chain::TurnUnavailable> {
        self.inner.sweep_history(now).await
    }
}

#[cfg(test)]
mod nearest_admission;
#[cfg(test)]
mod projection;
#[cfg(test)]
mod prompt_admission;
#[cfg(test)]
mod store_discovery;
#[cfg(test)]
mod write_markers;

#[test]
fn shared_window_weight_counts_deep_item_metadata() {
    use stravia_runtime_contract::protocol::ir::AiItemMetadata;

    let large = "reasoning-content-".repeat(16 * 1024);
    let baseline = freeze_items(vec![AiItem::output_text("body")]);
    let baseline_bytes = super::materialize::shared_window_bytes(&[baseline.as_slice()]);
    let cache = crate::runtime_cache::RuntimeCache::tinyufo(256 * 1024);
    assert!(cache.can_admit::<()>("generation.materialized", "small", baseline_bytes));
    let deep = (0..70).fold(
        serde_json::json!(large.clone()),
        |value, _| serde_json::json!({"nested": value}),
    );
    let number: serde_json::Value = serde_json::from_str(&"8".repeat(300 * 1024)).unwrap();
    for metadata in [
        serde_json::json!({"reasoning_content": large.clone()}),
        serde_json::json!([large.clone()]),
        serde_json::Value::Array(vec![serde_json::json!({}); 16 * 1024]),
        serde_json::json!({"deep": deep}),
        serde_json::json!({"number": number}),
    ] {
        let mut item = AiItem::output_text("body");
        item.meta = Some(AiItemMetadata::boxed(metadata));
        let item = FrozenItem::new(item);
        let bytes = super::materialize::shared_window_bytes(&[std::slice::from_ref(&item)]);
        assert!(
            !cache.can_admit::<()>("generation.materialized", "large", bytes),
            "metadata above the cache budget must not be admitted",
        );
    }
}

#[tokio::test]
async fn compaction_source_prefix_clear_hash_cache_restores_zero_copy_arc_unwrap() {
    let owner = principal("compaction-zero-copy-owner");
    let turn_chain = crate::turn_chain::test_store().await;
    let chain = GenerationChain::from_turn_chain(
        Arc::new(turn_chain),
        None,
        crate::runtime_cache::RuntimeCache::tinyufo(4 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let source_request_arc = Arc::new(AiRequest::new(
        "gpt-test",
        vec![user_message("turn-1"), AiItem::output_text("answer-1")],
    ));
    let mut workspace = DiscoveryWorkspace::new(&owner, true);
    let _ = chain
        .compaction_source_prefix(&owner, &source_request_arc, false, &mut workspace)
        .await
        .expect("compaction_source_prefix succeeds");
    assert!(
        workspace
            .clone_hash_cache_for(&source_request_arc)
            .is_some(),
        "discovery populated hash cache referencing source_request_arc"
    );
    assert!(
        Arc::strong_count(&source_request_arc) > 1,
        "workspace hash cache holds strong reference before clearing"
    );
    workspace.clear_hash_cache_for(&source_request_arc);
    assert_eq!(
        Arc::strong_count(&source_request_arc),
        1,
        "clearing temporary hash cache drops extra strong reference so Arc::unwrap_or_clone avoids cloning"
    );
    assert!(Arc::try_unwrap(source_request_arc).is_ok());
}
