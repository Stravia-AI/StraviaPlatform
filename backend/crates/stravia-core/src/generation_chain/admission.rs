use super::*;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::canonical;

pub(super) fn same_item_positions(left: &[AiItem], right: &[AiItem]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            canonical::history_items_equal(std::slice::from_ref(left), std::slice::from_ref(right))
        })
}

fn controls_digest_from_hash(controls_hash: &[u8; 32]) -> String {
    canonical::hash_hex(&crate::content_store::sha256_slices(&[
        b"stravia-prompt-admission-controls-v1\0",
        controls_hash,
    ]))
}

fn is_user_prompt(item: &AiItem) -> bool {
    if item.role != Role::User {
        return false;
    }
    match &item.content {
        MessageContent::Text(_) => true,
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::Image { .. }
                    | ContentBlock::Audio { .. }
                    | ContentBlock::File { .. }
                    | ContentBlock::Video { .. }
            )
        }),
    }
}

fn count_prompts(items: &[AiItem]) -> anyhow::Result<i64> {
    Ok(i64::try_from(
        items.iter().filter(|item| is_user_prompt(item)).count(),
    )?)
}

pub(super) fn compaction_prompt_counts(
    items: &[AiItem],
    window: Option<&std::ops::Range<usize>>,
) -> Option<(u64, u64)> {
    let included = |index: usize| !window.is_some_and(|range| range.contains(&index));
    let prompts = u64::try_from(
        items
            .iter()
            .enumerate()
            .filter(|(index, item)| included(*index) && is_user_prompt(item))
            .count(),
    )
    .ok()?;
    let turns = u64::try_from(
        items
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                included(*index)
                    && is_user_prompt(item)
                    && !matches!(&item.content, MessageContent::Blocks(blocks)
                if blocks.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })))
            })
            .count(),
    )
    .ok()?;
    Some((prompts, turns))
}

fn count_user_turns(items: &[AiItem]) -> anyhow::Result<i64> {
    Ok(i64::try_from(
        items
            .iter()
            .filter(|item| {
                is_user_prompt(item)
                    && !matches!(&item.content, MessageContent::Blocks(blocks)
            if blocks.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })))
            })
            .count(),
    )?)
}

/// 继承的 checkpoint 或父准入已不存在；两者都在提交前确认，写入已整体回滚。
fn replayed_state_is_gone(error: &anyhow::Error) -> bool {
    error.is::<crate::storage::traits::AdmissionParentMissing>()
        || matches!(
            error.downcast_ref(),
            Some(crate::plugin::PluginStorageError::MissingLineage)
        )
}

type HistoryProof = (i64, String, Vec<(i64, String)>);

struct SeededHistoryProof {
    count: i64,
    hash: [u8; 32],
    units_total: usize,
    digest: String,
    prefixes: Vec<(i64, String)>,
}

// One fold per item, with only temporary prefix digests, never retained text or
// a cumulative per-admission vector. Prefixes end at client item boundaries.
fn history_proof<'a>(
    items: impl IntoIterator<Item = &'a AiItem>,
    collect_prefixes: bool,
) -> anyhow::Result<HistoryProof> {
    let proof = history_proof_from_seed(
        canonical::history_context_hash(&[]),
        0,
        Vec::new(),
        items,
        collect_prefixes,
    )?;
    Ok((proof.count, proof.digest, proof.prefixes))
}

fn history_proof_from_seed<'a>(
    mut hash: [u8; 32],
    mut units_total: usize,
    mut prefixes: Vec<(i64, String)>,
    items: impl IntoIterator<Item = &'a AiItem>,
    collect_prefixes: bool,
) -> anyhow::Result<SeededHistoryProof> {
    let mut count =
        i64::try_from(units_total).map_err(|_| anyhow::anyhow!("history unit count overflow"))?;
    if !collect_prefixes {
        prefixes.clear();
    }
    for item in items {
        let (next, units) = canonical::append_history_context_hash_with_count(&hash, item);
        units_total = units_total
            .checked_add(units)
            .ok_or_else(|| anyhow::anyhow!("history unit count overflow"))?;
        count = count
            .checked_add(i64::try_from(units)?)
            .ok_or_else(|| anyhow::anyhow!("history unit count overflow"))?;
        hash = next;
        if collect_prefixes {
            prefixes.push((count, canonical::hash_hex(&hash)));
        }
    }
    Ok(SeededHistoryProof {
        count,
        hash,
        units_total,
        digest: canonical::hash_hex(&hash),
        prefixes,
    })
}

fn metadata_from_admission(entry: &crate::storage::PromptAdmission) -> Option<UserPromptMetadata> {
    let index = u64::try_from(entry.ordinal)
        .ok()
        .filter(|index| *index > 0)?;
    Some(UserPromptMetadata {
        user_prompt_index: index,
        user_turn_index: entry
            .user_turn_index
            .and_then(|index| u64::try_from(index).ok()),
        dialogue_prompt_index: entry
            .dialogue_prompt_index
            .and_then(|index| u64::try_from(index).ok()),
        context_window_id: entry.context_window_id,
        context_window_index: entry.context_window_index,
        user_prompt_id: entry.user_prompt_id.clone()?,
        user_prompt_created_at_ms: entry.user_prompt_created_at_ms?,
        client_conversation_id: entry.conversation_id.clone(),
        client_conversation_created_at_ms: entry.conversation_created_at_ms,
    })
}

impl GenerationChainWrite {
    pub(crate) fn prefix_view(
        &self,
    ) -> Option<&stravia_runtime_contract::protocol::ir::CanonicalPrefixView> {
        self.prefix_view.as_ref()
    }

    pub(crate) fn logical_turn(&self) -> Option<LogicalTurn> {
        self.logical_turn
    }

    /// Construct once per ModelTurn before request transforms; retries reuse it.
    pub(crate) fn history_boundary_candidate(&self) -> Option<HistoryBoundaryCandidate> {
        let context = self.atomic_context.as_ref()?;
        super::window::history_boundary_candidate_with_prefix(
            &context.admission_id,
            self.virtual_window?,
            &self.request,
            self.history_delta_start?,
            self.effective_prefix_view(),
        )
    }
    pub(crate) fn virtual_window(&self) -> Option<VirtualWindow> {
        self.virtual_window
    }
    pub(crate) fn client_conversation(&self) -> Option<(&str, i64)> {
        self.prompt_admission.as_ref().map(|entry| {
            (
                entry.conversation_id.as_str(),
                entry.conversation_created_at_ms,
            )
        })
    }
    pub(crate) fn atomic_conversation_context(
        &self,
    ) -> Option<crate::plugin::execution::AtomicConversationContext> {
        self.atomic_context.clone()
    }

    pub(crate) fn atomic_lease(&self) -> Option<crate::plugin::atomic_lease::AtomicLeaseGuard> {
        self.atomic_guard.clone()
    }

    pub(crate) fn composition_admission(&self) -> Option<(&str, &str)> {
        self.prompt_admission
            .as_ref()
            .map(|entry| (entry.id.as_str(), entry.conversation_id.as_str()))
    }

    pub(crate) fn user_prompt_metadata(&self) -> Option<UserPromptMetadata> {
        self.prompt_admission
            .as_ref()
            .and_then(metadata_from_admission)
    }

    #[cfg(test)]
    pub(crate) fn user_prompt_index(&self) -> Option<u64> {
        self.prompt_admission
            .as_ref()
            .and_then(|entry| u64::try_from(entry.ordinal).ok())
            .filter(|index| *index > 0)
    }

    /// Called after principal admission and before the first Model Turn.
    pub(crate) async fn admit_user_prompt(&mut self) -> anyhow::Result<()> {
        if self.prompt_admission.is_some()
            || self.atomic_context.is_some()
            || self.virtual_window.is_some()
        {
            return Ok(());
        }
        let Some(store) = self.chain.prompt_admissions.clone() else {
            return Ok(());
        };
        let _memory_history_guard = match store.memory_history_lock() {
            Some(lock) => Some(lock.read_owned().await),
            None => None,
        };
        if let Some(state) = &self.chain.atomic_state {
            // 分步 fork 没有 SQL 事务回滚能力，只能在内存历史锁覆盖两步时使用。
            anyhow::ensure!(
                state.is_sql_backed() == store.shares_sql_database()
                    && (state.is_sql_backed() || _memory_history_guard.is_some()),
                "incompatible atomic state and admission stores"
            );
        }
        let history_epoch = store.history_epoch().await?;
        if let Some(replayed) = self.replayed.take() {
            let strict_parent = std::mem::replace(&mut self.parent, replayed.parent);
            let Err(error) = self
                .admit_at_epoch(&store, history_epoch, replayed.delta_start)
                .await
            else {
                tracing::debug!(event = "lossy_replay_continued");
                return Ok(());
            };
            self.parent = strict_parent;
            // 更近节点的状态可能在查到之后被清理：存储层在提交前确认了这一点，首次写入已整体回滚，
            // 才按严格父节点重算一次。其他错误（包括提交结果未知）原样上抛。
            if !replayed_state_is_gone(&error) {
                return Err(error);
            }
            replay::log_fallback("state_cleared");
        }
        self.admit_at_epoch(&store, history_epoch, 0).await
    }

    /// `delta_start` 是 `request_delta` 中本轮新输入的起点。
    async fn admit_at_epoch(
        &mut self,
        store: &Arc<dyn crate::storage::PromptAdmissionStore>,
        history_epoch: i64,
        delta_start: usize,
    ) -> anyhow::Result<()> {
        let principal = self.principal.continuation_key();
        let discovery_cache = self
            .prefix_view
            .as_ref()
            .filter(|view| view.matches_request(&self.admission_input));
        let controls_hash = discovery_cache
            .map(DiscoveryHashCache::history_controls_hash)
            .unwrap_or_else(|| canonical::history_request_controls_hash(&self.admission_input));
        let controls = controls_digest_from_hash(&controls_hash);
        let explicit = self
            .admission_input
            .parameters
            .continuation
            .as_ref()
            .and_then(|c| c.previous_response_id())
            .is_some();
        let (history_count, prefix_digest, mut prefixes) = if explicit {
            if let Some((hash, units)) = self.parent.parent_client_context {
                let proof = history_proof_from_seed(
                    hash,
                    units,
                    Vec::new(),
                    self.request_delta.items.iter(),
                    false,
                )?;
                (proof.count, proof.digest, proof.prefixes)
            } else {
                history_proof(
                    self.parent
                        .parent_client_items
                        .iter()
                        .map(AsRef::as_ref)
                        .chain(self.request_delta.items.iter()),
                    false,
                )?
            }
        } else {
            let collect_prefixes = self.parent.parent_id.is_none();
            let proof = match discovery_cache {
                Some(cache) => {
                    let edges = cache.history_prefixes();
                    let (hash, units_total) = edges[cache.item_count()];
                    let prefixes = if collect_prefixes {
                        edges[1..]
                            .iter()
                            .map(|(digest, units)| {
                                Ok((i64::try_from(*units)?, canonical::hash_hex(digest)))
                            })
                            .collect::<anyhow::Result<Vec<_>>>()?
                    } else {
                        Vec::new()
                    };
                    SeededHistoryProof {
                        count: i64::try_from(units_total)?,
                        hash,
                        units_total,
                        digest: canonical::hash_hex(&hash),
                        prefixes,
                    }
                }
                _ => history_proof_from_seed(
                    canonical::history_context_hash(&[]),
                    0,
                    Vec::new(),
                    self.admission_input.items.iter(),
                    collect_prefixes,
                )?,
            };
            self.admission_hash_cache = Some(AdmissionHashCache {
                controls_hash,
                hash: proof.hash,
                units: proof.units_total,
            });
            (proof.count, proof.digest, proof.prefixes)
        };
        let has_proven_parent = self.parent.parent_id.is_some()
            || self.parent.parent_prompt_metadata.is_some()
            || self.parent.parent_logical_turn.is_some();
        let isolated = has_proven_parent
            && ((self.parent.parent_prompt_metadata.is_none()
                && self.parent.parent_logical_turn.is_none())
                || (self.chain.atomic_state.is_some()
                    && self.parent.parent_atomic_checkpoint_id.is_none())
                || (self.parent.ordinal_delta_unproven
                    && count_prompts(&self.request_delta.items)? != 0))
            || (!has_proven_parent && self.parent.compaction_input_range.is_some());
        let mut prefix_covers_boundary = false;
        let mut failed_prefix_start = None;
        let mut ambiguous_prefix = false;
        let (parent, base_metadata, increment, turn_increment) = if isolated {
            let items = &self.admission_input.items;
            let (before, after) = match self.parent.compaction_input_range.as_ref() {
                Some(range) if range.start <= range.end && range.end <= items.len() => {
                    (&items[..range.start], &items[range.end..])
                }
                Some(_) => anyhow::bail!("invalid compaction source window"),
                None => (items.as_slice(), &[][..]),
            };
            let prompts = count_prompts(before)?
                .checked_add(count_prompts(after)?)
                .ok_or_else(|| anyhow::anyhow!("prompt ordinal overflow"))?;
            let turns = count_user_turns(before)?
                .checked_add(count_user_turns(after)?)
                .ok_or_else(|| anyhow::anyhow!("user turn ordinal overflow"))?;
            (None, None, prompts, turns)
        } else if has_proven_parent {
            let delta = &self.request_delta.items[delta_start..];
            let increment = count_prompts(delta)?;
            let turn_increment = count_user_turns(delta)?;
            let metadata = self.parent.parent_prompt_metadata.clone();
            let parent = match self.parent.parent_prompt_admission_id.as_deref() {
                Some(id) => store.get(&principal, id).await?,
                None => None,
            };
            if parent
                .as_ref()
                .is_some_and(|entry| metadata_from_admission(entry) != metadata)
            {
                anyhow::bail!("generation parent admission metadata mismatch");
            }
            if let (Some(entry), Some(turn)) = (parent.as_ref(), self.parent.parent_logical_turn)
                && (entry.logical_turn_id != turn.id.to_string()
                    || entry.logical_turn_created_at_ms != turn.created_at_ms)
            {
                anyhow::bail!("generation parent logical turn mismatch");
            }
            // A legitimately swept admission is reanchored by the still-live
            // immutable Generation node, never by a truncated client window.
            (parent, metadata, increment, turn_increment)
        } else {
            // Exact input repeats are independent admissions, not inferred retries.
            prefixes.retain(|(count, _)| *count < history_count);
            let mut candidate: Option<crate::storage::PromptAdmission> = None;
            for entry in store
                .find_prefixes(&principal, &controls, &prefixes)
                .await?
            {
                match &candidate {
                    Some(old) if old.history_count > entry.history_count => continue,
                    Some(old) if old.history_count == entry.history_count => {
                        ambiguous_prefix = true;
                    }
                    _ => {
                        candidate = Some(entry);
                        ambiguous_prefix = false;
                    }
                }
            }
            if ambiguous_prefix {
                // Neither sibling proves ancestry. Do not borrow its state or
                // infer a position in either lineage from the visible history.
                candidate = None;
            }
            if self.chain.atomic_state.is_some()
                && candidate
                    .as_ref()
                    .is_some_and(|entry| !entry.atomic_lineage_created)
            {
                // Pre-atomic admissions cannot prove conversation-state ancestry.
                // Start a new virtual lineage, rather than retaining their identity.
                candidate = None;
            }
            let item_start = if let Some(entry) = candidate.as_ref() {
                prefixes
                    .iter()
                    .position(|(count, digest)| {
                        *count == entry.history_count && *digest == entry.prefix_digest
                    })
                    .map(|index| index + 1)
                    .ok_or_else(|| {
                        anyhow::anyhow!("prompt admission prefix is not an item boundary")
                    })?
            } else {
                0
            };
            failed_prefix_start = Some(item_start);
            prefix_covers_boundary = self
                .parent
                .compaction_input_range
                .as_ref()
                .is_some_and(|range| item_start >= range.end);
            let metadata = candidate.as_ref().and_then(metadata_from_admission);
            if candidate.as_ref().is_some_and(|entry| entry.ordinal > 0) && metadata.is_none() {
                anyhow::bail!("invalid prompt admission ordinal");
            }
            let delta = &self.admission_input.items[item_start..];
            (
                candidate,
                metadata,
                count_prompts(delta)?,
                count_user_turns(delta)?,
            )
        };
        let require_atomic = self.chain.atomic_state.is_some();
        let soft_lineage = if !isolated
            && !has_proven_parent
            && parent.is_none()
            && !ambiguous_prefix
            && !explicit
            && self.parent.compaction_input_range.is_none()
            && !self.admission_input.items.iter().any(AiItem::is_compaction)
        {
            let now_ms = chrono::Utc::now().timestamp_millis();
            match self.chain.soft_lineage.match_request(
                &principal,
                &self.admission_input.items,
                history_epoch,
                now_ms,
                require_atomic,
            ) {
                Some(matched) => Some(matched),
                None if self
                    .chain
                    .soft_lineage
                    .needs_cold_warm(&principal, history_epoch) =>
                {
                    warm_soft_lineage_from_store(
                        &self.chain,
                        store.as_ref(),
                        &self.principal,
                        &principal,
                        history_epoch,
                        now_ms,
                    )
                    .await;
                    self.chain.soft_lineage.match_request(
                        &principal,
                        &self.admission_input.items,
                        history_epoch,
                        now_ms,
                        require_atomic,
                    )
                }
                None => None,
            }
        } else {
            None
        };
        // A zero ordinal with absent turn counters is the durable representation of
        // an unproven ordinal, distinct from a proven history with no prompts.
        // A compacted suffix cannot establish how many prompts preceded it.
        let ordinal_unknown = soft_lineage.is_some()
            || ambiguous_prefix
            || (isolated
                && (explicit
                    || self.parent.compaction_input_range.is_some()
                    || self.parent.ordinal_delta_unproven))
            || (base_metadata.is_none()
                && !self.parent.parent_prompt_zero_proven
                && parent
                    .as_ref()
                    .is_none_or(|entry| entry.user_turn_index.is_none())
                && self.admission_input.items.iter().any(AiItem::is_compaction))
            || parent
                .as_ref()
                .is_some_and(|entry| entry.ordinal == 0 && entry.user_turn_index.is_none())
            || (has_proven_parent
                && !isolated
                && base_metadata.is_none()
                && parent.is_none()
                && !self.parent.parent_prompt_zero_proven);
        let base_ordinal = base_metadata
            .as_ref()
            .map_or(Ok(0), |metadata| i64::try_from(metadata.user_prompt_index))?;
        let ordinal = if ordinal_unknown {
            0
        } else {
            base_ordinal
                .checked_add(increment)
                .ok_or_else(|| anyhow::anyhow!("prompt ordinal overflow"))?
        };
        let inherited_window = self
            .parent
            .parent_virtual_window
            .or_else(|| {
                parent.as_ref().and_then(|entry| {
                    Some(VirtualWindow {
                        id: entry.context_window_id?,
                        index: entry.context_window_index?,
                    })
                })
            })
            .or_else(|| {
                base_metadata.as_ref().and_then(|metadata| {
                    Some(VirtualWindow {
                        id: metadata.context_window_id?,
                        index: metadata.context_window_index?,
                    })
                })
            });
        let window = if let Some(soft) = soft_lineage.as_ref() {
            VirtualWindow {
                id: uuid::Uuid::new_v4(),
                index: soft
                    .entry
                    .virtual_window
                    .map_or(1, |window| window.index.saturating_add(1)),
            }
        } else if self.window_proof_missing
            || (has_proven_parent
                && self.chain.atomic_state.is_some()
                && self.parent.parent_atomic_checkpoint_id.is_none())
        {
            VirtualWindow::root()
        } else if let Some(boundary) = self
            .pending_window_boundary
            .as_ref()
            .filter(|_| !prefix_covers_boundary)
        {
            match boundary.source_window {
                Some(source) => {
                    if inherited_window.is_some_and(|parent| parent != source) {
                        anyhow::bail!(
                            "compaction source window conflicts with generation ancestry"
                        );
                    }
                    source.install(&self.principal, boundary)?
                }
                None => VirtualWindow::root(),
            }
        } else {
            inherited_window.unwrap_or_else(VirtualWindow::root)
        };
        let admission_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let prompt_uuid = uuid::Uuid::new_v4();
        let prompt_uuid_str = prompt_uuid.to_string();
        let id = admission_id.clone();
        let created_at_ms = chrono::Utc::now().timestamp_millis();
        let inherited_turn = if isolated {
            None
        } else if let Some(soft) = soft_lineage.as_ref() {
            (soft.via_tool_continuation && !soft.user_after_match)
                .then_some(soft.entry.logical_turn)
                .flatten()
        } else if let Some(turn) = self.parent.parent_logical_turn {
            Some(turn)
        } else if let Some(entry) = parent.as_ref() {
            Some(LogicalTurn {
                id: uuid::Uuid::parse_str(&entry.logical_turn_id)?,
                created_at_ms: entry.logical_turn_created_at_ms,
            })
        } else if let Some(metadata) = base_metadata.as_ref() {
            Some(LogicalTurn {
                id: uuid::Uuid::parse_str(&metadata.user_prompt_id)?,
                created_at_ms: metadata.user_prompt_created_at_ms,
            })
        } else {
            None
        };
        let logical_turn = if let Some(soft) = soft_lineage.as_ref() {
            if soft.via_tool_continuation && !soft.user_after_match {
                inherited_turn.unwrap_or(LogicalTurn {
                    id: prompt_uuid,
                    created_at_ms,
                })
            } else {
                LogicalTurn {
                    id: prompt_uuid,
                    created_at_ms,
                }
            }
        } else if increment != 0 {
            LogicalTurn {
                id: prompt_uuid,
                created_at_ms,
            }
        } else {
            inherited_turn.unwrap_or(LogicalTurn {
                id: prompt_uuid,
                created_at_ms,
            })
        };
        let compaction_conversation: Option<(String, i64)> = if soft_lineage.is_none()
            && base_metadata.is_none()
            && parent.is_none()
            && let Some(boundary) = self
                .pending_window_boundary
                .as_ref()
                .filter(|_| !prefix_covers_boundary)
        {
            if let Some(meta) = boundary
                .user_prompt_metadata
                .as_ref()
                .filter(|_| !require_atomic || boundary.atomic_checkpoint_id.is_some())
            {
                Some((
                    meta.client_conversation_id.clone(),
                    meta.client_conversation_created_at_ms,
                ))
            } else if let Some(source_id) = boundary.source_generation_id.as_deref() {
                let source_node = stravia_runtime_contract::turn_chain::TurnNodeId::new(source_id);
                match self
                    .chain
                    .store
                    .materialize_generation(&self.principal, &source_node)
                    .await
                {
                    Ok(materialized) => {
                        if let Some(adm_id) =
                            materialized.effective_state.prompt_admission_id.as_deref()
                        {
                            match store.get(&principal, adm_id).await {
                                Ok(Some(entry))
                                    if !require_atomic || entry.atomic_lineage_created =>
                                {
                                    Some((entry.conversation_id, entry.conversation_created_at_ms))
                                }
                                Ok(_) => None,
                                Err(error) => {
                                    tracing::debug!(
                                        error = %error,
                                        source_generation_id = source_id,
                                        "failed to load compaction source prompt admission"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            error = %error,
                            source_generation_id = source_id,
                            "failed to materialize compaction source for conversation inheritance"
                        );
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let (conversation_id, conversation_created_at_ms) = if let Some(soft) =
            soft_lineage.as_ref()
        {
            (
                soft.entry.conversation_id.clone(),
                soft.entry.conversation_created_at_ms,
            )
        } else {
            base_metadata
                .as_ref()
                .map(|metadata| {
                    (
                        metadata.client_conversation_id.clone(),
                        metadata.client_conversation_created_at_ms,
                    )
                })
                .or_else(|| {
                    parent.as_ref().map(|entry| {
                        (
                            entry.conversation_id.clone(),
                            entry.conversation_created_at_ms,
                        )
                    })
                })
                .or(compaction_conversation)
                .or_else(|| inherited_turn.map(|turn| (turn.id.to_string(), turn.created_at_ms)))
                .unwrap_or_else(|| (prompt_uuid_str.clone(), created_at_ms))
        };
        let (user_prompt_id, user_prompt_created_at_ms) = if ordinal == 0 {
            (None, None)
        } else if increment == 0 {
            let metadata = base_metadata
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing prior user prompt identity"))?;
            (
                Some(metadata.user_prompt_id.clone()),
                Some(metadata.user_prompt_created_at_ms),
            )
        } else {
            (Some(prompt_uuid_str), Some(created_at_ms))
        };
        let mut parent_guard = None;
        let mut parent_checkpoint = soft_lineage
            .as_ref()
            .and_then(|soft| soft.entry.atomic_checkpoint_id.clone())
            .or_else(|| self.parent.parent_atomic_checkpoint_id.clone());
        if let Some(state) = &self.chain.atomic_state
            && parent_checkpoint.is_none()
            && self.parent.parent_id.is_none()
            && !isolated
            && let Some(parent_admission) = parent.as_ref()
        {
            // Capture failed admitted state under a separate fenced lease.
            let guard = crate::plugin::atomic_lease::AtomicLeaseGuard::acquire_at_epoch(
                state.clone(),
                principal.clone(),
                parent_admission.id.clone(),
                history_epoch,
            )
            .await?;
            let snapshot =
                stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
            guard.checkpoint(&snapshot).await?;
            parent_checkpoint = Some(snapshot);
            parent_guard = Some(guard);
        }
        let mut admission = crate::storage::PromptAdmission {
            context_window_id: Some(window.id),
            context_window_index: Some(window.index),
            atomic_lineage_created: self.chain.atomic_state.is_some(),
            logical_turn_id: logical_turn.id.to_string(),
            logical_turn_created_at_ms: logical_turn.created_at_ms,
            id,
            created_at_ms,
            conversation_id,
            conversation_created_at_ms,
            user_prompt_id,
            user_prompt_created_at_ms,
            // This counts host-declared user turns in the virtual lineage,
            // not the external client's native turnPosition.
            user_turn_index: if ordinal_unknown {
                None
            } else {
                match &base_metadata {
                    Some(metadata) => metadata.user_turn_index.map(i64::try_from).transpose()?,
                    None => parent
                        .as_ref()
                        .map_or(Some(0), |entry| entry.user_turn_index),
                }
                .map(|base| {
                    base.checked_add(turn_increment)
                        .ok_or_else(|| anyhow::anyhow!("user turn ordinal overflow"))
                })
                .transpose()?
            },
            dialogue_prompt_index: if ordinal_unknown {
                None
            } else {
                match &base_metadata {
                    Some(metadata) => metadata
                        .dialogue_prompt_index
                        .map(i64::try_from)
                        .transpose()?,
                    None => parent
                        .as_ref()
                        .map_or(Some(0), |entry| entry.dialogue_prompt_index),
                }
                .map(|base| {
                    base.checked_add(turn_increment)
                        .ok_or_else(|| anyhow::anyhow!("dialogue prompt ordinal overflow"))
                })
                .transpose()?
            },
            principal: principal.clone(),
            // Equal zero ordinals normally require equal logical turns; unknown
            // ordinals do not prove that two distinct turns have equal positions.
            parent_id: if ordinal_unknown {
                None
            } else {
                parent.map(|entry| entry.id)
            },
            ordinal,
            history_count,
            prefix_digest,
            controls_digest: controls,
        };
        let (atomic_context, atomic_guard) = if let Some(state) = &self.chain.atomic_state {
            if state.is_sql_backed() {
                let lease_id =
                    stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
                let (committed, lease_id, forked_parent) = state
                    .fork_atomic_state_and_insert_prompt_admission(
                        parent_checkpoint.clone(),
                        lease_id,
                        history_epoch,
                        admission,
                    )
                    .await?;
                admission = committed;
                drop(parent_guard);
                let guard = crate::plugin::atomic_lease::AtomicLeaseGuard::from_established(
                    state.clone(),
                    principal.clone(),
                    admission_id.clone(),
                    lease_id.clone(),
                    parent_checkpoint.filter(|_| forked_parent),
                );
                let context = crate::plugin::execution::AtomicConversationContext {
                    principal,
                    admission_id,
                    atomic_lease_id: lease_id,
                };
                (Some(context), Some(guard))
            } else {
                let guard = crate::plugin::atomic_lease::AtomicLeaseGuard::fork_at_epoch(
                    state.clone(),
                    principal.clone(),
                    admission_id.clone(),
                    parent_checkpoint.as_deref(),
                    history_epoch,
                )
                .await?;
                drop(parent_guard);
                if let Err(error) = store.insert_at_epoch(&admission, history_epoch).await {
                    guard.release_uncommitted_fork().await;
                    return Err(error);
                }
                let context = crate::plugin::execution::AtomicConversationContext {
                    principal,
                    admission_id,
                    atomic_lease_id: guard.lease_id().to_owned(),
                };
                (Some(context), Some(guard))
            }
        } else {
            store.insert_at_epoch(&admission, history_epoch).await?;
            (None, None)
        };
        self.history_delta_start = if let Some(start) = failed_prefix_start.filter(|_| {
            self.parent.parent_id.is_none()
                && self.parent.compaction_input_range.is_none()
                && self.request.items.len() == self.admission_input.items.len()
                && same_item_positions(&self.request.items, &self.admission_input.items)
        }) {
            Some(start)
        } else {
            let delta = &self.request_delta.items[delta_start..];
            self.request
                .items
                .len()
                .checked_sub(delta.len())
                .filter(|start| same_item_positions(&self.request.items[*start..], delta))
        };
        self.atomic_context = atomic_context;
        self.atomic_guard = atomic_guard;
        self.prompt_admission = Some(admission);
        self.admitted_history_epoch = Some(history_epoch);
        self.logical_turn = Some(logical_turn);
        self.virtual_window = Some(window);
        Ok(())
    }
}

const SOFT_LINEAGE_COLD_MAX_NODES: usize = 64;
const SOFT_LINEAGE_COLD_MAX_BYTES: usize = 4 * 1024 * 1024;

async fn warm_soft_lineage_from_store(
    chain: &GenerationChain,
    admissions: &dyn crate::storage::PromptAdmissionStore,
    owner: &Principal,
    principal_key: &str,
    history_epoch: i64,
    now_ms: i64,
) {
    let since = now_ms.saturating_sub(super::soft_lineage::SOFT_LINEAGE_TTL_MS);
    let recent_ids = match chain
        .store
        .list_recent_response_ids(owner, since, SOFT_LINEAGE_COLD_MAX_NODES)
        .await
    {
        Ok(ids) => ids,
        Err(error) => {
            tracing::debug!(
                error = %error,
                "failed to list recent response turns for soft-lineage cold warm"
            );
            return;
        }
    };
    let mut loaded_bytes = 0usize;
    for node_id in recent_ids {
        if chain.soft_lineage.has_run(node_id.as_str()) {
            continue;
        }
        let materialized = match chain.store.materialize_generation(owner, &node_id).await {
            Ok(materialized) => materialized,
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    turn_id = node_id.as_str(),
                    "skipping unavailable turn during soft-lineage cold warm"
                );
                continue;
            }
        };
        let output_len = materialized.last_client_output_len;
        if output_len == 0 || output_len > materialized.client_items.len() {
            continue;
        }
        let Some(admission_id) = materialized.effective_state.prompt_admission_id.as_deref() else {
            continue;
        };
        let admission = match admissions.get(principal_key, admission_id).await {
            Ok(Some(admission)) => admission,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    admission_id,
                    "failed to load prompt admission during soft-lineage cold warm"
                );
                continue;
            }
        };
        let split = materialized.client_items.len() - output_len;
        let input = &materialized.client_items[..split];
        let output = &materialized.client_items[split..];
        let Some(window) = super::soft_lineage::SoftLineageIndex::capture_delivered(input, output)
        else {
            continue;
        };
        loaded_bytes = loaded_bytes.saturating_add(window.bytes());
        let virtual_window = materialized.effective_state.virtual_window.or_else(|| {
            Some(VirtualWindow {
                id: admission.context_window_id?,
                index: admission.context_window_index?,
            })
        });
        let logical_turn = materialized.effective_state.logical_turn.or_else(|| {
            let id = uuid::Uuid::parse_str(&admission.logical_turn_id).ok()?;
            Some(LogicalTurn {
                id,
                created_at_ms: admission.logical_turn_created_at_ms,
            })
        });
        let entry = super::soft_lineage::SoftLineageEntry {
            history_epoch,
            conversation_id: admission.conversation_id,
            conversation_created_at_ms: admission.conversation_created_at_ms,
            atomic_checkpoint_id: materialized.effective_state.atomic_checkpoint_id.clone(),
            virtual_window,
            logical_turn,
        };
        chain.soft_lineage.insert_delivered(
            principal_key,
            node_id.as_str().to_owned(),
            window,
            entry,
            now_ms,
        );
        if loaded_bytes >= SOFT_LINEAGE_COLD_MAX_BYTES {
            break;
        }
    }
    chain
        .soft_lineage
        .mark_cold_warmed(principal_key, history_epoch);
}
