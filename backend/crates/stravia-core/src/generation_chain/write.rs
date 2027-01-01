use super::*;

fn result_ids(item: &AiItem) -> impl Iterator<Item = &str> {
    let top_level = (item.role == stravia_runtime_contract::protocol::ir::Role::Tool)
        .then_some(item.tool_call_id.as_deref())
        .flatten();
    let blocks = match &item.content {
        MessageContent::Blocks(blocks) => blocks.as_slice(),
        _ => &[],
    };
    top_level
        .into_iter()
        .chain(blocks.iter().filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        }))
}

pub(crate) fn apply_provider_reasoning(
    request: &mut Arc<AiRequest>,
    reasoning: &stravia_runtime_contract::protocol::ir::ReasoningConfig,
) {
    if request.reasoning.level != reasoning.level
        || request.reasoning.target_control != reasoning.target_control
    {
        Arc::make_mut(request).reasoning.clone_from(reasoning);
    }
}

impl GenerationChainWrite {
    pub(crate) fn request(&self) -> &AiRequest {
        &self.request
    }

    pub(crate) fn request_snapshot(&self) -> Arc<AiRequest> {
        Arc::clone(&self.request)
    }

    pub(crate) fn request_mut(&mut self) -> &mut AiRequest {
        // 任意可变借用都可能改写历史。在写入入口失效，而非等只读消费者发现失配。
        if let Some(proof) = &mut self.verified_prefix {
            proof.effective = None;
        }
        Arc::make_mut(&mut self.request)
    }

    fn discard_stale_effective(&mut self) {
        if let Some(proof) = &mut self.verified_prefix
            && proof
                .effective
                .as_ref()
                .is_some_and(|view| !view.matches_request(&self.request))
        {
            proof.effective = None;
        }
    }

    /// 只有补根会话不改变已核验的历史。先释放视图，避免它自身触发整窗 COW；
    /// 其他分支仍由 Arc 隔离。水合或已失效的请求不能重新取得证明。
    pub(crate) fn ensure_root_session(&mut self) {
        self.discard_stale_effective();
        if self.request.parameters.session.id.is_some() {
            return;
        }
        let root_id = self.root_id().to_owned();
        let proof = self.verified_prefix.as_mut().and_then(|proof| {
            proof.effective.take()?;
            Some(proof)
        });
        set_generation_session_id(Arc::make_mut(&mut self.request), root_id);
        if let Some(proof) = proof {
            proof.effective = Some(DiscoveryHashCache::new(Arc::clone(&self.request)));
        }
    }

    /// Share the immutable execution snapshot; edits use `request_mut` COW.
    pub(crate) fn request_shared(&self) -> Arc<AiRequest> {
        Arc::clone(&self.request)
    }

    /// 不可变客户端入参快照：与 `begin()` 期间写入 `DiscoveryHashCache` 的 `Arc` 指针一致。
    pub(crate) fn admission_input(&self) -> &Arc<AiRequest> {
        &self.admission_input
    }

    pub(crate) fn request_delta(&self) -> &AiRequest {
        &self.request_delta
    }

    pub(crate) fn processed_input_items(&self) -> usize {
        if self.parent.replace_effective_history {
            0
        } else {
            self.parent.processed_input_items
        }
    }

    /// Observation evidence only; never changes history, execution lineage or input.
    pub(crate) fn has_matching_pending_tool_result(&self) -> bool {
        // 历史编辑可使父节点退回早期工具调用；后续 Assistant 之前的结果是历史，
        // 不能把它当成本次工具续接，从而吞掉独立的新用户输入。
        let tail_start = self
            .request_delta
            .items
            .iter()
            .rposition(|item| item.role == stravia_runtime_contract::protocol::ir::Role::Assistant)
            .map_or(0, |index| index + 1);
        let tail = &self.request_delta.items[tail_start..];
        if self.parent.parent_id.is_none()
            || !tail.iter().any(|item| result_ids(item).next().is_some())
        {
            return false;
        }
        // begin retains the original client request_delta; only the execution
        // request is remapped. Never use hook/platform effective tool history here.
        let mut pending = std::collections::HashSet::new();
        for item in self.parent.parent_client_items.iter() {
            if item.role == stravia_runtime_contract::protocol::ir::Role::Assistant {
                for call in item.tool_calls.iter().flatten() {
                    if !call.id.is_empty() {
                        pending.insert(call.id.as_str());
                    }
                }
                if let MessageContent::Blocks(blocks) = &item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { id, .. } = block
                            && !id.is_empty()
                        {
                            pending.insert(id.as_str());
                        }
                    }
                }
            }
            for id in result_ids(item) {
                pending.remove(id);
            }
        }
        // Gemini may return a function-name alias instead of the normalized
        // client call ID. Use the execution path's same last-call alias rules.
        let aliases = tool_result_id_mapping(
            &self.parent.parent_client_items,
            &self.parent.parent_client_items,
        );
        tail.iter()
            .flat_map(result_ids)
            .any(|id| pending.contains(aliases.get(id).copied().unwrap_or(id)))
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn root_id(&self) -> &str {
        self.parent.root_id.as_deref().unwrap_or(&self.id)
    }

    /// 工具声明或模型改变会使普通可复用前缀失配。只允许按已交付的精确节点检查
    /// 原会话与完整客户端前缀；不恢复旧的请求控制或权限。
    pub(crate) async fn verified_child_delta(&self, generation: &str) -> Option<&[AiItem]> {
        if self.parent_id() == Some(generation) {
            return Some(&self.request_delta.items);
        }
        if crate::router::parent_id_from_request(&self.admission_input).is_some() {
            return None;
        }
        let delivered = self
            .chain
            .store
            .materialize_generation(&self.principal, &TurnNodeId::new(generation))
            .await
            .ok()?;
        let request = canonical_client_history_request(&self.admission_input);
        if delivered.client_history.as_ref()?.session_fingerprint
            != generation_session_fingerprint(&request)
        {
            return None;
        }
        let mut units = 0;
        for (index, item) in request.items.iter().enumerate() {
            units += stravia_runtime_contract::protocol::ir::canonical::history_unit_count(
                std::slice::from_ref(item),
            );
            if units >= delivered.client_item_units {
                if units != delivered.client_item_units
                    || !items_equal(&delivered.client_items, &request.items[..=index])
                {
                    return None;
                }
                let controls = self.admission_input.items.len() - request.items.len();
                return self.admission_input.items.get(controls + index + 1..);
            }
        }
        None
    }

    pub(crate) fn parent_id(&self) -> Option<&str> {
        self.parent.parent_id.as_deref()
    }

    pub(crate) fn crosses_compaction_boundary(&self) -> bool {
        self.parent.replacement_client_items.is_some()
    }

    pub(crate) fn record_inline_publications(
        &mut self,
        publications: &[crate::model_turn::CompactionPublication],
    ) {
        let mut publications = publications
            .iter()
            .filter(|publication| {
                matches!(
                    publication.mode,
                    crate::interaction_observation::CompactionMode::Inline
                )
            })
            .peekable();
        if publications.peek().is_none() {
            return;
        }
        let parent = Arc::make_mut(&mut self.parent);
        for publication in publications {
            parent.fresh_inline_states.push(publication.state.clone());
            parent
                .compaction_record_ids
                .push(publication.record_id.clone());
        }
        parent.compaction_record_ids.sort();
        parent.compaction_record_ids.dedup();
        // The client projection depends on the parent's inline states; capture
        // it again at persist time if a publication landed after staging.
        if let Some(staged) = self.staged.as_mut() {
            staged.projection = None;
        }
    }

    pub(crate) fn inherited_media_turns(&self) -> &[(usize, Vec<String>)] {
        &self.parent.media_turn_messages
    }

    pub(crate) fn observe_effective(&mut self, request: impl Into<Arc<AiRequest>>) {
        // The restoration owner supplies the client-shaped effective view.
        self.request = request.into();
        self.discard_stale_effective();
        self.provider_context = None;
    }

    /// 续接指纹必须来自提供方视图，不能包含交付投影新增的思考 Marker。
    pub(crate) fn observe_provider_response(&mut self, request: &AiRequest, response: &AiResponse) {
        let mut hash = self
            .cached_request_items_hash(&request.items)
            .unwrap_or_else(|| self.parent.request_context_hash(&request.items));
        for item in &response.items {
            hash = stravia_runtime_contract::protocol::ir::canonical::append_history_context_hash(
                &hash, item,
            );
        }
        self.provider_context = Some(ProviderHistoryContext {
            hash,
            controls:
                stravia_runtime_contract::protocol::ir::canonical::provider_request_controls_hash(
                    request,
                ),
            items: request.items.len() + response.items.len(),
            reasoning: request.reasoning.clone(),
        });
    }

    /// 发现父代后执行窗口与客户端窗口通常已分离，不能用准入视图代替执行视图。
    pub(crate) fn effective_prefix_view(&self) -> Option<&DiscoveryHashCache> {
        self.verified_prefix
            .as_ref()
            .and_then(|proof| proof.effective.as_ref())
            .or(self.prefix_view.as_ref())
            .filter(|view| view.matches_request(&self.request))
    }

    fn cached_request_items_hash(&self, items: &[AiItem]) -> Option<[u8; 32]> {
        self.cached_request_items_hash_with_prefix(items, self.effective_prefix_view())
    }

    fn cached_request_items_hash_with_prefix(
        &self,
        items: &[AiItem],
        prefix: Option<&DiscoveryHashCache>,
    ) -> Option<[u8; 32]> {
        if let Some(hash) = prefix.and_then(|view| view.cached_history_hash(items)) {
            return Some(hash);
        }
        let cached = self.admission_hash_cache?;
        if items.len() != self.admission_input.items.len() {
            return None;
        }
        if items.as_ptr() == self.admission_input.items.as_ptr()
            || stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                items,
                &self.admission_input.items,
            )
        {
            Some(cached.hash)
        } else {
            None
        }
    }

    pub(crate) fn stage(
        &mut self,
        response: &mut AiResponse,
        source: &GenerationSource,
        upstream_response_id: Option<String>,
    ) -> bool {
        if !generation_node_is_legal(response)
            || !client_projection_is_valid(
                stravia_protocol_codec::transform::ProtocolTransform::inferred_ingress(
                    &self.request_delta,
                ),
                response,
            )
        {
            return false;
        }
        if let Some(source) = source.thinking_source() {
            source.stamp_response(response);
        }
        if let Some(context) = &self.provider_context {
            // 只采用 Target 映射出的控制；脱敏正文和平台说明不能成为本地历史。
            apply_provider_reasoning(&mut self.request, &context.reasoning);
            self.discard_stale_effective();
        }
        attach_persisted_profile(response, &self.request, self.parent.parent_id.as_deref());
        let context = self.provider_context.as_ref().map(|context| (context.hash, context.items)).unwrap_or_else(|| {
            let mut hash = self
                .cached_request_items_hash(&self.request.items)
                .unwrap_or_else(|| self.parent.request_context_hash(&self.request.items));
            for item in &response.items {
                hash = stravia_runtime_contract::protocol::ir::canonical::append_history_context_hash(&hash, item);
            }
            (hash, self.request.items.len() + response.items.len())
        });
        let (mut effective_state, upstream_response_id) = match source {
            GenerationSource::Target(source) => (
                GenerationChainState::from_request_with_context(
                    &self.request,
                    &source.namespace,
                    Option::<ProtocolId>::None,
                    context,
                )
                .with_protocol_identity(source.protocol.as_ref())
                .with_provider_model(&source.actual_model)
                .with_selected_target_key(&source.target_id),
                upstream_response_id,
            ),
            GenerationSource::Warmup => (
                GenerationChainState::from_request_with_context(
                    &self.request,
                    RESPONSES_WARMUP_NAMESPACE,
                    Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24),
                    context,
                ),
                None,
            ),
            GenerationSource::Hook { protocol } => (
                GenerationChainState::from_request_with_context(
                    &self.request,
                    "hook",
                    Some(*protocol),
                    context,
                ),
                None,
            ),
        };
        // 上游续接证明使用实际发送的工具；可继承的请求仍只保留客户端声明。
        if let Some(provider) = &self.provider_context {
            effective_state.canonical_controls_fingerprint =
                stravia_runtime_contract::protocol::ir::canonical::hash_hex(&provider.controls);
        }
        // Gemini 的流式活动顺序和非流式签名配对只在实际编码时确定。
        let projection = if ProtocolTransform::inferred_ingress(&self.request_delta)
            == Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA)
        {
            None
        } else {
            let projected = match self.project_delivery(response, None) {
                Ok(projected) => projected,
                Err(error) => {
                    tracing::warn!(%error, "failed to project client generation history");
                    return false;
                }
            };
            self.register_projection(&projected);
            Some(projected)
        };
        self.staged = Some(StagedGeneration {
            child_marker: None,
            response: response.clone(),
            upstream_response_id,
            effective_state,
            projection,
        });
        true
    }

    fn project_delivery(
        &self,
        response: &AiResponse,
        gemini_output: Option<Vec<AiItem>>,
    ) -> Result<ProjectedClientCommit, TurnCommitError> {
        project_client_commit_cached_with_prefix(
            &self.parent,
            &self.request_delta,
            response,
            self.admission_hash_cache
                .map(|cache| (self.admission_input.as_ref(), cache)),
            gemini_output,
            self.verified_prefix.as_ref(),
        )
    }

    fn register_projection(&mut self, projected: &ProjectedClientCommit) {
        self.commit_fence = Some(self.chain.pending_commits.register(
            self.principal.clone(),
            self.id.clone(),
            self.parent.parent_id.clone(),
            projected,
        ));
    }

    pub(crate) fn stage_gemini_delivery(
        &mut self,
        output: Vec<AiItem>,
    ) -> Result<(), TurnCommitError> {
        let staged = self.staged.as_ref().expect("staged before delivery");
        let projected = self.project_delivery(&staged.response, Some(output))?;
        self.register_projection(&projected);
        self.staged
            .as_mut()
            .expect("staged before delivery")
            .projection = Some(projected);
        Ok(())
    }

    pub(crate) fn record_child_marker(&mut self, reference: String) {
        self.staged
            .as_mut()
            .expect("staged child delivery")
            .child_marker = Some(reference);
    }

    #[cfg(test)]
    pub(crate) async fn persist(&mut self) -> Result<(), PersistError> {
        let result = self.persist_holding_fence().await;
        self.resolve_commit_fence();
        result
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "generation_chain.history.persist",
        skip_all,
        fields(status)
    )]
    pub(crate) async fn persist_holding_fence(&mut self) -> Result<(), PersistError> {
        let result = self.persist_inner().await;
        tracing::Span::current()
            .record("status", if result.is_ok() { "completed" } else { "error" });
        if result.is_err() {
            self.resolve_commit_fence();
        }
        result
    }

    fn resolve_commit_fence(&mut self) {
        if let Some(fence) = self.commit_fence.take() {
            fence.resolve();
        }
    }

    pub(crate) fn take_commit_fence(&mut self) -> Option<GenerationCommitFence> {
        self.commit_fence.take()
    }

    async fn persist_inner(&mut self) -> Result<(), PersistError> {
        let staged = self.staged.as_mut().ok_or(PersistError::NotStaged)?;
        let projection = staged.projection.take();
        let mut staged = staged.clone();
        staged.effective_state.prompt_admission_id = self
            .prompt_admission
            .as_ref()
            .map(|admission| admission.id.clone());
        staged.effective_state.prompt_metadata = self.user_prompt_metadata();
        staged.effective_state.prompt_zero_proven =
            self.prompt_admission.as_ref().is_some_and(|admission| {
                admission.ordinal == 0 && admission.user_turn_index == Some(0)
            });
        staged.effective_state.virtual_window = self.virtual_window;
        staged.effective_state.logical_turn = self.logical_turn;
        let mut inline_checkpoint = None;
        let mut pending_turns_backup: Option<Vec<crate::plugin::atomic_lease::PendingModelTurn>> =
            None;
        if let Some(guard) = &self.atomic_guard {
            let checkpoint =
                stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
            if guard.store().is_sql_backed() && self.chain.store.has_sql_turn_chain() {
                if let Some(failure) = guard.failure() {
                    let error = crate::plugin::PluginStorageError::from(failure);
                    return Err(PersistError::Store(match error {
                        crate::plugin::PluginStorageError::StaleOperation
                        | crate::plugin::PluginStorageError::MissingLineage => {
                            TurnCommitError::AtomicStateUnavailable
                        }
                        other => TurnCommitError::Storage(other.to_string()),
                    }));
                }
                let pending_model_turns = guard.take_pending_model_turns();
                pending_turns_backup = Some(pending_model_turns.clone());
                inline_checkpoint = Some(crate::turn_chain::InlineAtomicCheckpoint {
                    admission_id: guard.admission_id().to_owned(),
                    lease_id: guard.lease_id().to_owned(),
                    checkpoint_id: checkpoint.clone(),
                    pending_model_turns,
                });
            } else {
                guard.checkpoint(&checkpoint).await.map_err(|error| {
                    PersistError::Store(match error {
                        crate::plugin::PluginStorageError::StaleOperation
                        | crate::plugin::PluginStorageError::MissingLineage => {
                            TurnCommitError::AtomicStateUnavailable
                        }
                        other => TurnCommitError::Storage(other.to_string()),
                    })
                })?;
            }
            staged.effective_state.atomic_checkpoint_id = Some(checkpoint);
        }
        let redaction_references = if self.chain.records_redaction_references {
            self.request
                .meta
                .redaction
                .references()
                .map_err(PersistError::Redaction)?
        } else {
            Vec::new()
        };
        // 客户端提交的 Marker reference 只按存在性解析，发布会话状态不再参与提交。
        let mut marker_references =
            crate::history_marker::history_marker_commit_references(&self.request_delta.items);
        marker_references.extend(crate::history_marker::history_marker_commit_references(
            &staged.response.items,
        ));
        marker_references.extend(staged.child_marker.take());
        marker_references.sort_unstable();
        marker_references.dedup();
        if let Some(store) = &self.chain.history_markers {
            let resolved = store
                .resolve_many(&self.principal, &marker_references)
                .await
                .map_err(PersistError::HistoryMarker)?;
            for (_, marker) in marker_references.iter().zip(resolved) {
                if let Some(turn_id) = marker
                    .as_ref()
                    .and_then(|marker| marker.segment.as_ref())
                    .and_then(media_turn_id)
                    && !staged
                        .response
                        .trusted_media_turn_ids
                        .iter()
                        .any(|existing| existing == turn_id)
                {
                    staged
                        .response
                        .trusted_media_turn_ids
                        .push(turn_id.to_owned());
                }
            }
        }
        let projected = match projection {
            Some(projected) => projected,
            None => self
                .project_delivery(&staged.response, None)
                .map_err(PersistError::Store)?,
        };
        let soft_lineage_record =
            match (self.admitted_history_epoch, self.prompt_admission.as_ref()) {
                (Some(history_epoch), Some(admission)) => {
                    super::soft_lineage::SoftLineageIndex::capture_delivered(
                        &self.admission_input.items,
                        &staged.response.items,
                    )
                    .map(|window| {
                        (
                            window,
                            super::soft_lineage::SoftLineageEntry {
                                history_epoch,
                                conversation_id: admission.conversation_id.clone(),
                                conversation_created_at_ms: admission.conversation_created_at_ms,
                                atomic_checkpoint_id: staged
                                    .effective_state
                                    .atomic_checkpoint_id
                                    .clone(),
                                virtual_window: self.virtual_window,
                                logical_turn: self.logical_turn,
                            },
                        )
                    })
                }
                _ => None,
            };
        if let Some(guard) = &self.atomic_guard {
            guard.mark_fork_tainted();
        }
        // 投影重放与 SQL 事务持有较大的异步状态，不将其内嵌到每层交付 Future。
        let result = Box::pin(self.chain.store.save_projected_with_prefix(
            GenerationChainCommit {
                principal: self.principal.clone(),
                id: self.id.clone(),
                parent: &self.parent,
                request_delta: &self.request_delta,
                effective_request: Some(&self.request),
                response: staged.response,
                upstream_response_id: staged.upstream_response_id,
                effective_state: staged.effective_state,
                marker_references,
                redaction_references,
            },
            projected,
            inline_checkpoint,
            self.verified_prefix.as_ref(),
        ))
        .await;
        if let Err(error) = &result
            && let Some(guard) = &self.atomic_guard
        {
            if let Some(turns) = pending_turns_backup.take() {
                guard.restore_pending_model_turns(turns);
            }
            if matches!(error, TurnCommitError::AtomicStateUnavailable) {
                guard.record_external_failure(&crate::plugin::PluginStorageError::StaleOperation);
            }
        }
        if result.is_ok()
            && let Some((window, entry)) = soft_lineage_record
        {
            self.chain.soft_lineage.insert_delivered(
                &self.principal.continuation_key(),
                self.id.clone(),
                window,
                entry,
                chrono::Utc::now().timestamp_millis(),
            );
        }
        result.map_err(PersistError::Store)
    }
}

#[cfg(test)]
mod snapshot_ownership_tests {
    use super::*;

    async fn discovered_write() -> (GenerationChainWrite, AiResponse) {
        let chain = test_chain().await;
        let owner = Principal::new("owner");
        let mut question = AiItem::output_text("question");
        question.role = Role::User;
        let mut root = chain
            .begin(
                owner.clone(),
                AiRequest::new("model", vec![question.clone()]),
            )
            .await
            .unwrap();
        let mut response = AiResponse::new("response", "model");
        response.items = vec![AiItem::output_text("answer")];
        assert!(root.stage(&mut response, &GenerationSource::Warmup, None));
        root.persist().await.unwrap();
        let mut next = question.clone();
        next.content = MessageContent::Text(Arc::new("next".into()));
        let request = AiRequest::new("model", vec![question, AiItem::output_text("answer"), next]);
        let other = chain
            .begin(Principal::new("other"), request.clone())
            .await
            .unwrap();
        let mut other = other;
        other.ensure_root_session();
        assert!(other.verified_prefix.is_none());
        let mut reordered = request.clone();
        reordered.items.swap(0, 1);
        assert!(
            chain
                .begin(owner.clone(), reordered)
                .await
                .unwrap()
                .verified_prefix
                .is_none()
        );
        (chain.begin(owner, request).await.unwrap(), response)
    }

    #[tokio::test]
    async fn root_session_reissues_only_an_existing_execution_proof() {
        let (mut write, _) = discovered_write().await;
        let before = Arc::as_ptr(&write.request);
        let items = write.request.items.as_ptr();
        let admission = write.admission_input().clone();
        let view = write.effective_prefix_view().unwrap();
        view.history_prefixes();
        assert!(write.request.parameters.session.id.is_none());
        write.ensure_root_session();
        assert_eq!(before, Arc::as_ptr(&write.request));
        assert_eq!(items, write.request.items.as_ptr());
        assert!(Arc::ptr_eq(&admission, write.admission_input()));
        assert_eq!(
            write.request.parameters.session.id.as_deref(),
            Some(write.root_id())
        );
        let view = write.effective_prefix_view().unwrap().clone();
        assert!(Arc::ptr_eq(view.request(), &write.request));
        assert!(view.cached_history_hash(&write.request.items).is_none());
        view.history_prefixes();
        write.ensure_root_session();
        assert!(Arc::ptr_eq(view.request(), &write.request));
        assert!(
            write
                .effective_prefix_view()
                .unwrap()
                .cached_history_hash(&write.request.items)
                .is_some()
        );
    }

    #[tokio::test]
    async fn root_session_isolates_branches_and_never_certifies_changed_history() {
        let (write, _) = discovered_write().await;
        let mut branch = write.clone();
        branch.ensure_root_session();
        assert!(!Arc::ptr_eq(&write.request, &branch.request));
        assert!(write.request.parameters.session.id.is_none());
        assert!(branch.effective_prefix_view().is_some());
        let mut existing = write.clone();
        set_generation_session_id(existing.request_mut(), "client-session");
        existing.ensure_root_session();
        assert_eq!(
            existing.request.parameters.session.id.as_deref(),
            Some("client-session")
        );
        let mut changed = write.clone();
        changed.request_mut().items.clear();
        changed.ensure_root_session();
        assert!(changed.effective_prefix_view().is_none());
        let mut replaced = write;
        let weak = Arc::downgrade(&replaced.request);
        replaced.observe_effective(AiRequest::new("model", vec![]));
        assert!(weak.upgrade().is_none());
        replaced.ensure_root_session();
        assert!(replaced.effective_prefix_view().is_none());
    }

    #[tokio::test]
    async fn discovered_proof_is_bound_to_owner_and_immutable_snapshots() {
        use stravia_runtime_contract::protocol::ir::canonical;
        let (mut write, response) = discovered_write().await;
        let proof = write
            .verified_prefix
            .as_ref()
            .expect("verified full client prefix");
        let view = &proof.admission;
        let (hash, units) = view.history_prefixes()[view.item_count()];
        write.admission_hash_cache = Some(AdmissionHashCache {
            hash,
            units,
            controls_hash: view.history_controls_hash(),
        });
        let check_projection = |write: &GenerationChainWrite| {
            let projected = write.project_delivery(&response, None).unwrap();
            let uncached =
                project_client_commit(&write.parent, &write.request_delta, &response).unwrap();
            assert_eq!(
                projected.client_history.context_fingerprint,
                uncached.client_history.context_fingerprint
            );
            assert_eq!(projected.client_item_units, uncached.client_item_units);
        };
        check_projection(&write);
        Arc::make_mut(&mut write.request_delta).items[0] = AiItem::output_text("changed delta");
        check_projection(&write);
        let snapshot = write.effective_prefix_view().unwrap().clone();
        let original = snapshot.history_prefixes().last().unwrap().0;
        assert_eq!(
            write.cached_request_items_hash(&write.request.items),
            Some(original)
        );
        write.request_mut().items[0] = AiItem::output_text("changed prefix");
        assert!(write.effective_prefix_view().is_none());
        assert_eq!(snapshot.cached_history_hash(&write.request.items), None);
        assert_eq!(write.cached_request_items_hash(&write.request.items), None);
        assert_ne!(
            canonical::history_context_hash(&write.request.items),
            original
        );
    }

    #[tokio::test]
    async fn cloned_writes_isolate_effective_edits_from_client_delta_and_other_legs() {
        let chain = test_chain().await;
        let mut request = AiRequest::new("model", vec![AiItem::output_text("client input")]);
        request.generation.temperature = Some(0.75);
        let original = chain
            .begin(Principal::new("owner"), request)
            .await
            .expect("begin generation");
        let mut edited = original.clone();
        edited.request_mut().items = vec![AiItem::output_text("leg-specific input")];
        edited.request_mut().generation.temperature = Some(0.25);

        assert_eq!(
            original.request().items[0].content.to_text(),
            "client input"
        );
        assert_eq!(
            edited.request_delta().items[0].content.to_text(),
            "client input"
        );
        assert_ne!(
            original.request().generation.temperature,
            edited.request().generation.temperature
        );

        let effective = Arc::new(AiRequest::new(
            "model",
            vec![AiItem::output_text("effective input")],
        ));
        edited.observe_effective(Arc::clone(&effective));
        edited.request_mut().items[0] = AiItem::output_text("later leg edit");

        assert_eq!(effective.items[0].content.to_text(), "effective input");
        assert_eq!(
            original.request().items[0].content.to_text(),
            "client input"
        );
        assert_eq!(
            edited.request_delta().items[0].content.to_text(),
            "client input"
        );
        assert_eq!(
            edited.request().items[0].content.to_text(),
            "later leg edit"
        );
    }
}

fn media_turn_id(segment: &crate::history_marker::HiddenHistorySegment) -> Option<&str> {
    let crate::history_marker::HiddenHistorySegment::Platform {
        result:
            ContentBlock::ToolResult {
                content,
                is_error: Some(false) | None,
                ..
            },
        ..
    } = segment
    else {
        return None;
    };
    content.get("artifacts")?.as_array()?;
    let report = content.get("report")?.as_object()?;
    report.get("answer")?.as_str()?;
    report.get("artifacts")?.as_array()?;
    report.get("limitations")?.as_array()?;
    content.get("completion")?.as_str()?;
    content
        .get("path")?
        .as_str()?
        .strip_prefix("stravia://turns/")
        .filter(|turn_id| stravia_runtime_contract::identifier::is_accepted_llm_id(turn_id))
}

#[cfg(test)]
mod media_turn_tests {
    use super::*;

    fn segment(report: serde_json::Value) -> crate::history_marker::HiddenHistorySegment {
        crate::history_marker::HiddenHistorySegment::Platform {
            call: stravia_runtime_contract::protocol::ir::ToolCall {
                id: "external-call".into(),
                name: "StraviaRead".into(),
                arguments: "{}".into(),
                format: Default::default(),
            },
            result: ContentBlock::ToolResult {
                tool_use_id: "external-call".into(),
                content: serde_json::json!({
                    "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "completion": "complete",
                    "artifacts": [],
                    "report": report,
                }),
                content_kind: Some(
                    stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                ),
                is_error: None,
                cache_control: None,
            },
        }
    }

    #[test]
    fn media_turn_identity_uses_report_schema_not_shared_tool_name() {
        let media = segment(serde_json::json!({
            "answer": "description",
            "artifacts": [],
            "limitations": [],
        }));
        assert_eq!(media_turn_id(&media), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        let search = segment(serde_json::json!({
            "answer": "result",
            "sources": [],
        }));
        assert_eq!(media_turn_id(&search), None);
    }
}
