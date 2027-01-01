use super::*;
use crate::router::{ContinuationLookup, ContinuationTarget};

/// Trusted request-local evidence; never constructed from client-writable IR.
/// Only continuation metadata is retained, not the materialized history.
#[derive(Clone, Debug, Default)]
pub(crate) enum GenerationParentTarget {
    #[default]
    Unresolved,
    Resolved(Arc<ParentContinuationProof>),
}

#[derive(Clone, Debug)]
pub(crate) struct ParentContinuationProof {
    principal: Principal,
    parent_id: Option<String>,
    root_id: Option<String>,
    target: Option<String>,
    expires_at: Option<std::time::Instant>,
    upstream_response_id: Option<String>,
    state: Option<GenerationChainState>,
}

impl GenerationParentTarget {
    pub(crate) fn absent(principal: &Principal) -> Self {
        Self::Resolved(Arc::new(ParentContinuationProof {
            principal: principal.clone(),
            parent_id: None,
            root_id: None,
            target: None,
            expires_at: None,
            upstream_response_id: None,
            state: None,
        }))
    }

    pub(crate) fn affinity_root(&self, principal: &Principal, parent_id: &str) -> Option<&str> {
        match self {
            Self::Resolved(proof) if proof.matches(principal, parent_id) => {
                proof.root_id.as_deref()
            }
            _ => None,
        }
    }

    pub(crate) fn preferred_target(
        &self,
        principal: &Principal,
        parent_id: &str,
    ) -> Option<String> {
        match self {
            Self::Resolved(proof) if proof.matches(principal, parent_id) => proof.target.clone(),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn route_evidence(
        principal: &Principal,
        parent_id: &str,
        target: &str,
        expires_at: std::time::Instant,
    ) -> Self {
        Self::Resolved(Arc::new(ParentContinuationProof {
            principal: principal.clone(),
            parent_id: Some(parent_id.to_owned()),
            root_id: None,
            target: Some(target.to_owned()),
            expires_at: Some(expires_at),
            upstream_response_id: None,
            state: None,
        }))
    }
}

impl ParentContinuationProof {
    fn matches(&self, principal: &Principal, parent_id: &str) -> bool {
        &self.principal == principal
            && self.parent_id.as_deref() == Some(parent_id)
            && self
                .expires_at
                .is_some_and(|expiry| expiry > std::time::Instant::now())
    }
}

impl GenerationChain {
    pub(crate) fn continuation_lookup(&self) -> Arc<dyn ContinuationLookup> {
        Arc::new(GenerationChainContinuationLookup {
            chain: self.clone(),
        })
    }
}

impl GenerationChainWrite {
    pub(crate) fn parent_target(&self) -> GenerationParentTarget {
        if self.parent.parent_id.is_some() && self.parent.parent_expires_at.is_none() {
            // Unknown-TTL adapters must freshly validate the parent on every lookup.
            return GenerationParentTarget::Unresolved;
        }
        GenerationParentTarget::Resolved(Arc::new(ParentContinuationProof {
            principal: self.principal.clone(),
            parent_id: self.parent.parent_id.clone(),
            root_id: self.parent.root_id.clone(),
            target: self
                .parent
                .parent_state
                .as_ref()
                .map(|state| &state.selected_target_key)
                .or(self.parent.parent_target_key.as_ref())
                .filter(|key| !key.is_empty())
                .cloned(),
            expires_at: self.parent.parent_expires_at,
            upstream_response_id: self.parent.parent_upstream_response_id.clone(),
            // Source-only ancestry deliberately has no execution state.
            state: self.parent.parent_state.clone(),
        }))
    }
}

struct GenerationChainContinuationLookup {
    chain: GenerationChain,
}

#[async_trait]
impl ContinuationLookup for GenerationChainContinuationLookup {
    async fn preferred_target(&self, principal: &Principal, request: &AiRequest) -> Option<String> {
        let parent_id = crate::router::parent_id_from_request(request)?;
        let materialized = self
            .chain
            .store
            .materialize_generation(principal, &TurnNodeId::new(parent_id))
            .await
            .ok()?;
        (!materialized.effective_state.selected_target_key.is_empty())
            .then(|| materialized.effective_state.selected_target_key.clone())
    }

    async fn prepare(
        &self,
        principal: &Principal,
        target: ContinuationTarget<'_>,
        parent: &GenerationParentTarget,
        request: &mut Arc<AiRequest>,
        full_fallback: &mut Option<Arc<AiRequest>>,
    ) -> Option<String> {
        *full_fallback = None;
        let parent_id = crate::router::parent_id_from_request(request)?;
        let materialized = match parent {
            GenerationParentTarget::Unresolved => self
                .chain
                .store
                .materialize_generation(principal, &TurnNodeId::new(&parent_id))
                .await
                .ok(),
            GenerationParentTarget::Resolved(_) => None,
        };
        let continuation = match parent {
            GenerationParentTarget::Unresolved => materialized.as_ref().map(|materialized| {
                (
                    materialized.upstream_response_id.as_ref(),
                    Some(&materialized.effective_state),
                    (materialized.expires_at > std::time::Instant::now())
                        .then_some(materialized.expires_at),
                )
            }),
            GenerationParentTarget::Resolved(proof) if proof.matches(principal, &parent_id) => {
                Some((
                    proof.upstream_response_id.as_ref(),
                    proof.state.as_ref(),
                    proof.expires_at,
                ))
            }
            GenerationParentTarget::Resolved(_) => None,
        };
        let candidate_state = GenerationChainState::from_request_with_prefix(
            request,
            target.namespace,
            target.protocol,
            target.prefix,
        )
        .with_provider_model(target.actual_model);
        if continuation.is_some_and(|(upstream_id, state, expires_at)| {
            prepare_upstream(
                upstream_id,
                state,
                expires_at,
                request,
                &candidate_state,
                target.allow_ephemeral_response,
                full_fallback,
            )
        }) {
            crate::router::parent_id_from_request(request)
        } else {
            crate::router::clear_previous_response_id(Arc::make_mut(request));
            None
        }
    }
}

pub(super) fn prepare_upstream(
    upstream_response_id: Option<&String>,
    parent_state: Option<&GenerationChainState>,
    parent_expires_at: Option<std::time::Instant>,
    request: &mut Arc<AiRequest>,
    candidate_state: &GenerationChainState,
    allow_ephemeral_response: bool,
    full_fallback: &mut Option<Arc<AiRequest>>,
) -> bool {
    *full_fallback = None;
    if !(request_preserves_upstream_response(request) || allow_ephemeral_response)
        || !candidate_state.supports_open_responses_continuation()
    {
        return false;
    }
    let (Some(upstream_id), Some(parent_state)) = (upstream_response_id, parent_state) else {
        return false;
    };
    // 客户端前缀命中不证明出口工具相同，例如同一对话的插件声明可能已改变。
    if !parent_state.compatible_continuation(candidate_state)
        || request.items.len() < parent_state.context_messages
        || history_context_fingerprint(&request.items[..parent_state.context_messages])
            != parent_state.context_fingerprint
    {
        return false;
    }
    if parent_expires_at.is_some_and(|expiry| expiry <= std::time::Instant::now()) {
        return false;
    }
    use stravia_runtime_contract::protocol::ir::instructions::{
        preserve_inline_boundary, validate_before_split,
    };
    let Ok(leading) = validate_before_split(&request.items) else {
        return false;
    };
    // Snapshot only after every continuation gate succeeds, immediately before
    // discarding history or replacing protocol controls.
    let mut fallback = Arc::clone(request);
    if crate::router::parent_id_from_request(&fallback).is_some() {
        crate::router::clear_previous_response_id(Arc::make_mut(&mut fallback));
    }
    let request = Arc::make_mut(request);
    let split = parent_state.context_messages;
    if split > leading && preserve_inline_boundary(&mut request.items[split..]).is_err() {
        return false;
    }
    *full_fallback = Some(fallback);
    // 续接已证明系统块相同。前导消息随上游历史保留，不再把其中的块重发为
    // instructions；没有前导消息时，Responses 的顶层 instructions 每轮都需重发。
    if leading > 0 && split >= leading {
        request.meta.system_blocks.clear();
    }
    request.items = request.items.split_off(split);
    crate::router::stamp_previous_response_id(request, upstream_id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;

    fn evidence(principal: &Principal, expires_at: std::time::Instant) -> GenerationParentTarget {
        let history = AiRequest::new("model", vec![AiItem::output_text("history")]);
        GenerationParentTarget::Resolved(Arc::new(ParentContinuationProof {
            principal: principal.clone(),
            parent_id: Some("parent".into()),
            root_id: Some("root".into()),
            target: Some("provider:model".into()),
            expires_at: Some(expires_at),
            upstream_response_id: Some("upstream".into()),
            state: Some(GenerationChainState::from_request(
                &history,
                "provider:model",
                Some(OPEN_RESPONSES_2026_04_24),
            )),
        }))
    }

    fn request(parent: &str) -> Arc<AiRequest> {
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::output_text("history"), AiItem::output_text("delta")],
        );
        crate::router::stamp_previous_response_id(&mut request, parent);
        Arc::new(request)
    }

    fn target(namespace: &str) -> ContinuationTarget<'_> {
        ContinuationTarget {
            namespace,
            protocol: Some(OPEN_RESPONSES_2026_04_24),
            actual_model: "model",
            allow_ephemeral_response: true,
            prefix: None,
        }
    }

    #[test]
    fn responses_system_blocks_are_not_repeated_after_trimming_leading_items() {
        use stravia_runtime_contract::protocol::ir::{
            Role,
            canonical::{cache_controls_hash, history_request_controls_hash},
            instructions::append_system_blocks,
        };
        let state = |request: &AiRequest| {
            GenerationChainState::from_request(request, "provider", Some(OPEN_RESPONSES_2026_04_24))
        };
        let mut system = AiItem::output_text("client");
        system.role = Role::System;
        let mut history = AiRequest::new("model", vec![system, AiItem::output_text("first")]);
        history.parameters.store = Some(true);
        let cold = history.clone();
        history
            .meta
            .system_blocks
            .insert("project".into(), (0, "original".into()));
        let parent = state(&history);
        let mut first = history.clone();
        append_system_blocks(&mut first);
        assert_eq!(first.items[0].content.to_text(), "client\n\noriginal");
        for block in ["original", "updated"] {
            let mut next = history.clone();
            next.items.push(AiItem::output_text("next"));
            next.meta
                .system_blocks
                .insert("project".into(), (0, block.into()));
            let candidate = state(&next);
            let mut request = Arc::new(next);
            let mut fallback = None;
            let continued = prepare_upstream(
                Some(&"upstream".to_string()),
                Some(&parent),
                None,
                &mut request,
                &candidate,
                false,
                &mut fallback,
            );
            assert_eq!(continued, block == "original");
            append_system_blocks(Arc::make_mut(&mut request));
            assert!(request.instructions.is_none());
            let full = if let Some(mut fallback) = fallback {
                assert_eq!(request.items.len(), 1);
                append_system_blocks(Arc::make_mut(&mut fallback));
                fallback
            } else {
                request
            };
            assert_eq!(
                full.items[0].content.to_text(),
                format!("client\n\n{block}")
            );
        }
        assert_eq!(
            history_request_controls_hash(&history),
            history_request_controls_hash(&cold)
        );
        assert_ne!(cache_controls_hash(&history), cache_controls_hash(&cold));
    }

    #[test]
    fn responses_continuation_resends_request_level_blocks_without_leading_items() {
        use stravia_runtime_contract::protocol::ir::instructions::append_system_blocks;
        let state = |request: &AiRequest| {
            GenerationChainState::from_request(request, "provider", Some(OPEN_RESPONSES_2026_04_24))
        };
        let mut history = AiRequest::new("model", vec![AiItem::output_text("first")]);
        history.parameters.store = Some(true);
        history.instructions = Some("client".into());
        history
            .meta
            .system_blocks
            .insert("project".into(), (0, "extra".into()));
        let parent = state(&history);
        history.items.push(AiItem::output_text("next"));
        let candidate = state(&history);
        let mut request = Arc::new(history);
        let mut fallback = None;
        assert!(prepare_upstream(
            Some(&"upstream".to_string()),
            Some(&parent),
            None,
            &mut request,
            &candidate,
            false,
            &mut fallback
        ));
        append_system_blocks(Arc::make_mut(&mut request));
        assert_eq!(request.instructions.as_deref(), Some("client\n\nextra"));
    }

    #[test]
    fn inline_instruction_delta_keeps_original_boundary_and_validates_prefix() {
        use stravia_runtime_contract::protocol::ir::{
            ContentBlock, MessageContent, Role, ToolCall,
            instructions::materialize_inline_instructions,
        };
        for mode in ["valid", "non_text", "pending"] {
            let prefix = if mode == "pending" {
                AiItem::function_call(ToolCall {
                    id: "a".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                    format: Default::default(),
                })
            } else {
                AiItem::output_text("history")
            };
            let mut history = AiRequest::new("model", vec![prefix]);
            history.parameters.store = Some(true);
            let state = |request: &AiRequest| {
                GenerationChainState::from_request(
                    request,
                    "provider",
                    Some(OPEN_RESPONSES_2026_04_24),
                )
            };
            let parent = state(&history);
            let mut hook = AiItem::output_text("hook");
            hook.role = Role::System;
            if mode == "non_text" {
                hook.content = MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                }]);
            }
            let mut next = AiItem::output_text("next");
            next.role = Role::User;
            history.items.extend([hook, next]);
            let candidate = state(&history);
            let mut request = Arc::new(history);
            let mut fallback = None;
            let continued = prepare_upstream(
                Some(&"upstream".to_owned()),
                Some(&parent),
                None,
                &mut request,
                &candidate,
                false,
                &mut fallback,
            );
            assert_eq!(continued, mode == "valid");
            let items = &mut Arc::make_mut(&mut request).items;
            let result = materialize_inline_instructions(items);
            if continued {
                assert_eq!(result, Ok(0));
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].role, Role::User);
                assert_eq!(
                    items[0].content.to_text(),
                    "<system-reminder>hook</system-reminder>"
                );
                assert_eq!(items[1].content.to_text(), "next");
                assert_eq!(fallback.unwrap().items[1].role, Role::System);
            } else {
                assert!(result.is_err(), "{mode}");
            }
        }
    }

    #[test]
    fn inline_instruction_delta_after_configuration_updates_stays_a_user_reminder() {
        use serde_json::json;
        use stravia_protocol_codec::transform::ProtocolTransform;
        use stravia_runtime_contract::protocol::ir::instructions::materialize_inline_instructions;

        let endpoint = OPEN_RESPONSES_2026_04_24;
        let pair = ProtocolTransform::global()
            .bind(endpoint, endpoint)
            .unwrap();
        for controls in [1, 3] {
            let mut input = vec![json!({"role":"user","content":"history"})];
            input.extend(std::iter::repeat_n(
                json!({"type":"configuration_update","text":{"verbosity":"low"}}),
                controls,
            ));
            input.extend([
                json!({"role":"system","content":"hook"}),
                json!({"role":"user","content":"next"}),
            ]);
            let mut history = pair
                .decode_request(json!({"model":"model","store":true,"input":input}))
                .unwrap();
            let delta = history.items.split_off(1);
            let parent = GenerationChainState::from_request(&history, "provider", endpoint);
            history.items.extend(delta);
            let candidate = GenerationChainState::from_request(&history, "provider", endpoint);
            let mut request = Arc::new(history);
            let mut fallback = None;
            assert!(prepare_upstream(
                Some(&"upstream".to_owned()),
                Some(&parent),
                None,
                &mut request,
                &candidate,
                false,
                &mut fallback
            ));
            let mut delta = Arc::unwrap_or_clone(request);
            materialize_inline_instructions(&mut delta.items).unwrap();
            let wire = pair.encode_request(delta).unwrap().body;
            assert_eq!(wire["previous_response_id"], "upstream");
            assert_eq!(wire["input"][0]["text"]["verbosity"], "low");
            assert_eq!(wire["input"][controls]["role"], "user");
            assert_eq!(
                wire["input"][controls]["content"][0]["text"],
                "<system-reminder>hook</system-reminder>"
            );
            assert_eq!(wire["input"][controls + 1]["content"][0]["text"], "next");
        }
    }

    #[tokio::test]
    async fn trusted_parent_prepares_delta_and_preserves_complete_fallback() {
        let lookup = test_chain().await.continuation_lookup();
        let owner = Principal::new("owner");
        let proof = evidence(
            &owner,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let mut request = request("parent");
        let original_items = request.items.clone();
        let mut fallback = None;
        assert_eq!(
            lookup
                .prepare(
                    &owner,
                    target("provider:model"),
                    &proof,
                    &mut request,
                    &mut fallback
                )
                .await
                .as_deref(),
            Some("upstream")
        );
        assert_eq!(request.items.len(), 1);
        assert_eq!(request.items[0].content.to_text(), "delta");
        let fallback = fallback.expect("complete replay");
        assert!(items_equal(&fallback.items, &original_items));
        assert!(crate::router::parent_id_from_request(&fallback).is_none());
    }

    #[tokio::test]
    async fn trusted_proof_does_not_bypass_history_controls_or_protocol_gates() {
        let lookup = test_chain().await.continuation_lookup();
        let owner = Principal::new("owner");
        let proof = evidence(
            &owner,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        for mode in ["history", "controls", "protocol"] {
            let mut request = request("parent");
            let mut target = target("provider:model");
            match mode {
                "history" => Arc::make_mut(&mut request).items[0] = AiItem::output_text("changed"),
                "controls" => Arc::make_mut(&mut request).instructions = Some("changed".into()),
                "protocol" => target.protocol = None,
                _ => unreachable!(),
            }
            let original_items = request.items.clone();
            let mut fallback = None;
            assert_eq!(
                lookup
                    .prepare(&owner, target, &proof, &mut request, &mut fallback)
                    .await,
                None,
                "{mode}"
            );
            assert!(items_equal(&request.items, &original_items), "{mode}");
            assert!(
                crate::router::parent_id_from_request(&request).is_none(),
                "{mode}"
            );
            assert!(fallback.is_none(), "{mode}");
        }
    }

    #[tokio::test]
    async fn invalid_or_source_only_proofs_preserve_complete_history() {
        let lookup = test_chain().await.continuation_lookup();
        let owner = Principal::new("owner");
        let valid = evidence(
            &owner,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let expired = evidence(
            &owner,
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        );
        let mut source_only = valid.clone();
        if let GenerationParentTarget::Resolved(proof) = &mut source_only {
            Arc::make_mut(proof).state = None;
        }
        assert_eq!(
            source_only.preferred_target(&owner, "parent").as_deref(),
            Some("provider:model")
        );
        for (principal, parent, namespace, proof) in [
            (
                Principal::new("foreign"),
                "parent",
                "provider:model",
                valid.clone(),
            ),
            (
                owner.clone(),
                "other-parent",
                "provider:model",
                valid.clone(),
            ),
            (owner.clone(), "parent", "provider:model", expired),
            (owner.clone(), "parent", "other-target", valid),
            (owner.clone(), "parent", "provider:model", source_only),
        ] {
            let mut request = request(parent);
            let original_items = request.items.clone();
            let mut fallback = None;
            assert_eq!(
                lookup
                    .prepare(
                        &principal,
                        target(namespace),
                        &proof,
                        &mut request,
                        &mut fallback
                    )
                    .await,
                None
            );
            assert!(items_equal(&request.items, &original_items));
            assert!(crate::router::parent_id_from_request(&request).is_none());
            assert!(fallback.is_none());
        }
    }
}
