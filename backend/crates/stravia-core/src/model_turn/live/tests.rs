use super::{
    AttemptDeadlineGuard, UPSTREAM_FINISHED, UPSTREAM_NOT_STARTED, UPSTREAM_STARTED,
    UpstreamLocalWork, VendorDriverHandle, prepare_protected_reasoning, thinking_authority,
};
use crate::router::{RoutePolicyState, TargetRuntimeState};
use std::sync::{Arc, atomic::AtomicU8};
use std::time::{Duration, Instant};
use stravia_runtime_contract::Deadline;
use stravia_runtime_contract::protocol::ids::{
    ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, OPEN_RESPONSES_2026_04_24,
};
use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest};
use stravia_runtime_contract::thinking_provenance::{ThinkingProvenance, ThinkingSource};

#[test]
fn clean_pre_output_failure_requires_a_definitive_rejection_after_send() {
    use super::{AttemptFailure, is_clean_pre_output_failure};
    use stravia_runtime_contract::protocol::ir::AiErrorKind;
    let started = AtomicU8::new(UPSTREAM_STARTED);
    let finished = AtomicU8::new(UPSTREAM_STARTED | UPSTREAM_FINISHED);
    let cancelled = AttemptFailure::terminal("cancelled", "cancelled");
    assert!(is_clean_pre_output_failure(
        &cancelled,
        &AtomicU8::new(UPSTREAM_NOT_STARTED)
    ));
    assert!(!is_clean_pre_output_failure(&cancelled, &started));
    for status in [400, 401, 402, 403, 404, 413, 422, 429, 502, 503, 529] {
        let local = AttemptFailure::terminal("local_error", "failed").with_status(Some(status));
        assert!(!is_clean_pre_output_failure(&local, &finished));
        let failure = AttemptFailure::terminal("upstream_error", "rejected")
            .upstream_origin()
            .with_status(Some(status));
        assert!(is_clean_pre_output_failure(&failure, &finished));
        assert!(!is_clean_pre_output_failure(&failure, &started));
    }
    for status in [408, 500, 504, 524] {
        let failure = AttemptFailure::terminal("upstream_error", "uncertain")
            .upstream_origin()
            .with_status(Some(status));
        assert!(!is_clean_pre_output_failure(&failure, &finished));
    }
    for kind in [AiErrorKind::Timeout, AiErrorKind::UnexpectedEof] {
        let failure =
            AttemptFailure::upstream(kind, Some(503), "upstream_error", "uncertain", None)
                .with_status(Some(503));
        assert!(!is_clean_pre_output_failure(&failure, &finished));
    }
}

#[test]
fn mapped_content_filter_is_not_a_definitive_rejection() {
    for status in [Some(500), None] {
        let failure = super::classify_upstream_failure(
            Some(super::AiErrorKind::ContentFiltered),
            status,
            None,
            None,
            None,
        );
        assert!(!super::is_clean_pre_output_failure(
            &failure,
            &AtomicU8::new(UPSTREAM_STARTED | UPSTREAM_FINISHED)
        ));
    }
}

#[test]
fn stream_rejection_after_message_start_keeps_fork() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind, AiStreamDelta};
    for status in [429, 503] {
        let error = AiStreamDelta::StreamError {
            error: AiError::new(AiErrorKind::InvalidRequest, "rejected").with_status(status),
        };
        let failure = super::stream_delta_failure(&error, false);
        for started in [false, true] {
            let state = AtomicU8::new(UPSTREAM_STARTED);
            let observe = |delta: &AiStreamDelta| {
                drop(UpstreamLocalWork::begin(
                    &state,
                    Deadline::fixed(Instant::now() + Duration::from_secs(60)),
                    delta,
                ))
            };
            if started {
                observe(&AiStreamDelta::MessageStart {
                    id: "response".into(),
                    model: "model".into(),
                });
            }
            observe(&error);
            state.fetch_or(UPSTREAM_FINISHED, std::sync::atomic::Ordering::Release);
            assert_eq!(
                super::is_clean_pre_output_failure(&failure, &state),
                !started
            );
        }
    }
}

#[tokio::test]
async fn uncertain_auth_failure_survives_refresh_rejection() -> anyhow::Result<()> {
    check_retry_fork(stravia_vendor_sdk::ErrorKind::Auth, Some(503)).await
}

#[tokio::test]
async fn uncertain_continuation_survives_replay_before_send_failure() -> anyhow::Result<()> {
    check_retry_fork(stravia_vendor_sdk::ErrorKind::ContinuationNotFound, None).await
}

async fn check_retry_fork(
    kind: stravia_vendor_sdk::ErrorKind,
    refresh_status: Option<u16>,
) -> anyhow::Result<()> {
    use crate::plugin::atomic_lease::AtomicLeaseGuard;
    use crate::storage::{MemoryStorage, Storage};
    let storage = MemoryStorage::new(vec![], vec![], vec![]);
    let store = storage.vendor_plugins();
    let epoch = store.history_epoch().await?;
    let root =
        AtomicLeaseGuard::fork_at_epoch(store.clone(), "owner".into(), "root", None, epoch).await?;
    root.checkpoint("parent").await?;
    let lease = AtomicLeaseGuard::fork_at_epoch(
        store.clone(),
        "owner".into(),
        "child",
        Some("parent"),
        epoch,
    )
    .await?;
    let state = AtomicU8::new(UPSTREAM_STARTED | UPSTREAM_FINISHED);
    let first = super::classify_vendor_kind(kind, None, None);
    super::record_retry_failure(Some(&lease), &state, &first);
    let last = if refresh_status.is_some() {
        super::classify_vendor_kind(stravia_vendor_sdk::ErrorKind::Auth, refresh_status, None)
    } else {
        state.store(UPSTREAM_NOT_STARTED, std::sync::atomic::Ordering::Release);
        super::AttemptFailure::terminal("cancelled", "cancelled")
    };
    assert!(super::is_clean_pre_output_failure(&last, &state));
    super::settle_turn_fork(&lease, false, None).await;
    store
        .renew_atomic_state_lease("owner", "child", lease.lease_id())
        .await?;
    Ok(())
}

#[tokio::test]
async fn successful_leg_prevents_later_503_from_releasing_the_shared_fork() -> anyhow::Result<()> {
    use crate::plugin::atomic_lease::AtomicLeaseGuard;
    use crate::storage::{MemoryStorage, Storage};
    let storage = MemoryStorage::new(vec![], vec![], vec![]);
    let store = storage.vendor_plugins();
    let epoch = store.history_epoch().await?;
    let root =
        AtomicLeaseGuard::fork_at_epoch(store.clone(), "owner".into(), "root", None, epoch).await?;
    root.checkpoint("parent").await?;
    let leg = AtomicLeaseGuard::fork_at_epoch(
        store.clone(),
        "owner".into(),
        "child",
        Some("parent"),
        epoch,
    )
    .await?;
    super::settle_turn_fork(&leg, true, None).await;
    let failure = super::AttemptFailure::terminal("upstream_error", "rejected")
        .upstream_origin()
        .with_status(Some(503));
    assert!(super::is_clean_pre_output_failure(
        &failure,
        &AtomicU8::new(UPSTREAM_STARTED | UPSTREAM_FINISHED)
    ));
    super::settle_turn_fork(&leg.clone(), false, None).await;
    assert!(leg.is_fork_tainted());
    store
        .renew_atomic_state_lease("owner", "child", leg.lease_id())
        .await?;
    Ok(())
}

#[test]
fn generation_session_affinity_isolates_principal_target_and_root() {
    let owner = stravia_runtime_contract::Principal::new("owner");
    let other = stravia_runtime_contract::Principal::new("other");
    let affinity = super::generation_session_affinity(&owner, "provider:model", "root-one");
    for (principal, target, root) in [
        (&other, "provider:model", "root-one"),
        (&owner, "provider:other-model", "root-one"),
        (&owner, "other-provider:model", "root-one"),
        (&owner, "provider:model", "root-two"),
    ] {
        assert_ne!(
            affinity,
            super::generation_session_affinity(principal, target, root)
        );
    }
}

#[test]
fn parent_session_transport_affinity_matches_real_parent_and_is_scoped() {
    let principal = stravia_runtime_contract::Principal::new("owner");
    let other = stravia_runtime_contract::Principal::new("other");
    let target = "provider:model";
    let mut parent = AiRequest::new("model", Vec::new());
    parent.parameters.session.id = Some("real-parent-session".into());
    let fingerprint = crate::generation_chain::generation_session_fingerprint(&parent).unwrap();
    let actual_parent_affinity =
        super::namespace_fingerprint(&(principal.continuation_key(), target, fingerprint.as_str()));
    let mut child = AiRequest::new("model", Vec::new());
    child.parameters.session.id = Some("child-session".into());
    child.parameters.session.parent_id = parent.parameters.session.id.clone();
    let label = child.parameters.session.parent_id.as_deref().unwrap();
    let child_parent_affinity = super::scoped_session_transport_affinity(&principal, target, label);
    assert_eq!(child_parent_affinity, actual_parent_affinity);
    assert_ne!(child_parent_affinity, label);
    assert_ne!(
        child_parent_affinity,
        super::scoped_session_transport_affinity(&other, target, label),
    );
    assert_ne!(
        child_parent_affinity,
        super::scoped_session_transport_affinity(&principal, "other:model", label),
    );
    assert_ne!(
        child_parent_affinity,
        super::scoped_session_transport_affinity(&principal, target, "different-parent"),
    );
}

#[test]
fn thinking_provenance_trusts_signing_scope_not_target_wiring() {
    let target = ThinkingSource {
        namespace: "target-namespace".into(),
        protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
        actual_model: "target-model".into(),
        target_id: "target-id".into(),
        authority: Some("deployment-a".into()),
        issued: Vec::new(),
    };
    let native = AiItem::thinking("reasoning", Some("signature".into()));
    let stamped = |source: ThinkingSource| {
        let mut item = native.clone();
        source.stamp_item(&mut item);
        item
    };
    let other_scope = ThinkingSource {
        authority: Some("deployment-b".into()),
        ..target.clone()
    };
    let gemini = ThinkingSource {
        protocol: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into()),
        ..target.clone()
    };
    let plugin = ThinkingSource {
        protocol: Some("acme/custom-wire".into()),
        ..target.clone()
    };
    let mut malformed = native.clone();
    malformed.meta = Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({"__stravia_thinking_source": "invalid"}),
        ),
    );
    let cases = [
        (
            "no provenance record",
            &target,
            native.clone(),
            ThinkingProvenance::Unknown,
        ),
        (
            "malformed record",
            &target,
            malformed,
            ThinkingProvenance::Unknown,
        ),
        (
            // 路由 Target、代理或选项不同，只要签发作用域相同仍可证明。
            "same scope, different Target wiring",
            &target,
            stamped(ThinkingSource {
                namespace: "other-namespace".into(),
                actual_model: "other-model".into(),
                target_id: "other-target".into(),
                ..target.clone()
            }),
            ThinkingProvenance::Own,
        ),
        (
            "same protocol, other deployment or credential",
            &target,
            stamped(other_scope.clone()),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "same protocol family under an alias",
            &target,
            stamped(ThinkingSource {
                protocol: Some("anthropic-messages".into()),
                ..other_scope.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "other protocol",
            &target,
            stamped(ThinkingSource {
                protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
                ..other_scope.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "plugin protocol against a known protocol",
            &target,
            stamped(ThinkingSource {
                protocol: Some("acme/custom-wire".into()),
                ..other_scope.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "same plugin protocol identity",
            &plugin,
            stamped(ThinkingSource {
                authority: Some("deployment-b".into()),
                ..plugin.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "record without protocol",
            &target,
            stamped(ThinkingSource {
                protocol: None,
                ..other_scope.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "model change on a protocol without model binding",
            &target,
            stamped(ThinkingSource {
                actual_model: "other-model".into(),
                ..other_scope.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "Gemini model change",
            &gemini,
            stamped(ThinkingSource {
                actual_model: "other-model".into(),
                authority: Some("deployment-b".into()),
                ..gemini.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "Gemini same model, other deployment",
            &gemini,
            stamped(ThinkingSource {
                authority: Some("deployment-b".into()),
                ..gemini.clone()
            }),
            ThinkingProvenance::Foreign("deployment-b".into()),
        ),
        (
            "legacy record with the same namespace",
            &target,
            stamped(ThinkingSource {
                authority: None,
                ..target.clone()
            }),
            ThinkingProvenance::Own,
        ),
        (
            "legacy record with another namespace",
            &target,
            stamped(ThinkingSource {
                namespace: "other-namespace".into(),
                authority: None,
                ..target.clone()
            }),
            ThinkingProvenance::Unknown,
        ),
        (
            "legacy record with another namespace and protocol",
            &target,
            stamped(ThinkingSource {
                namespace: "other-namespace".into(),
                protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
                authority: None,
                ..target.clone()
            }),
            ThinkingProvenance::Unknown,
        ),
    ];
    for (case, current, item, expected) in &cases {
        let stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) = &item.content
        else {
            panic!("blocks");
        };
        assert_eq!(current.provenance(item, &blocks[0]), *expected, "{case}");
    }
}

#[test]
fn protected_reasoning_preserves_native_responses_developer_media() {
    use serde_json::json;
    use stravia_protocol_codec::transform::ProtocolTransform;

    let endpoint = OPEN_RESPONSES_2026_04_24;
    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(endpoint.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: None,
        issued: Vec::new(),
    };
    let pair = ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap();
    let mut request = pair.decode_request(json!({"model":"model","input":[
        {"role":"user","content":"start"},
        {"type":"reasoning","summary":[{"type":"summary_text","text":"review"}],"encrypted_content":"foreign"},
        {"role":"developer","content":[
            {"type":"input_image","image_url":"https://example.test/chart.png"},
            {"type":"input_file","file_url":"https://example.test/chart.pdf"}
        ]}
    ]})).unwrap();
    assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
    let body = pair.encode_request(request).unwrap().body;
    let input = &body["input"];
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[1]["content"][0]["text"], "review");
    assert!(input[1].get("encrypted_content").is_none());
    assert_eq!(input[2]["role"], "developer");
    assert_eq!(
        input[2]["content"][0]["image_url"],
        "https://example.test/chart.png"
    );
    assert_eq!(
        input[2]["content"][1]["file_url"],
        "https://example.test/chart.pdf"
    );
}

#[test]
fn protected_reasoning_preserves_antigravity_step_roles_before_gemini_encoding() {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};

    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: None,
        issued: Vec::new(),
    };
    for role in [Role::System, Role::Developer] {
        for hidden in [false, true] {
            let mut user = AiItem::output_text("start");
            user.role = Role::User;
            let mut assistant = AiItem::output_text("reply");
            let mut blocks = vec![ContentBlock::Text {
                text: "reply".to_owned().into(),
                cache_control: None,
            }];
            if hidden {
                blocks.push(ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                });
            }
            assistant.content = MessageContent::Blocks(blocks);
            let mut hook = AiItem::output_text("hook");
            hook.role = role;
            let mut next = AiItem::output_text("next");
            next.role = Role::User;
            let mut request = AiRequest::new("model", vec![user, assistant, hook, next]);
            assert_eq!(
                prepare_protected_reasoning(&mut request, &source, None),
                Ok(hidden)
            );
            assert!(request.items.iter().map(|item| item.role).eq([
                Role::User,
                Role::Assistant,
                role,
                Role::User
            ]));
            assert!(request.meta.vendor.egress.is_empty());
        }
    }
}

#[test]
fn protected_reasoning_keeps_inline_instruction_after_removing_first_item() {
    use stravia_runtime_contract::protocol::ir::{
        Role, instructions::materialize_inline_instructions,
    };
    let endpoint = OPEN_RESPONSES_2026_04_24;
    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(endpoint.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: None,
        issued: Vec::new(),
    };
    let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap();
    let mut request = pair
        .decode_request(serde_json::json!({"model":"model","input":[
            {"type":"reasoning","summary":[],"encrypted_content":"foreign"},
            {"role":"developer","content":"hook"},
            {"role":"user","content":"next"}
        ]}))
        .unwrap();
    assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
    assert_eq!(request.items[0].role, Role::Developer);
    let mut outgoing: AiRequest =
        serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    materialize_inline_instructions(&mut outgoing.items).unwrap();
    let body = pair.encode_request(outgoing).unwrap().body;
    assert_eq!(body["input"][0]["role"], "user");
    assert!(
        body["input"][0]
            .to_string()
            .contains("<system-reminder>hook</system-reminder>")
    );
    assert!(!body.to_string().contains("__stravia_inline_instruction"));
}

#[test]
fn protected_reasoning_keeps_gemini_hook_inline_after_removing_first_item() {
    use serde_json::json;
    use stravia_protocol_codec::transform::ProtocolTransform;

    let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(endpoint.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: None,
        issued: Vec::new(),
    };
    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, endpoint)
        .unwrap();
    for raw in [
        None,
        Some(json!({"parts":[{"text":"first"},{"text":"second"}]})),
    ] {
        let mut request = pair
            .decode_request(json!({"model":"model","input":[
                {"type":"reasoning","summary":[],"encrypted_content":"foreign"},
                {"role":"developer","content":"hook"},
                {"role":"user","content":"next"}
            ]}))
            .unwrap();
        if let Some(system) = &raw {
            request
                .meta
                .vendor
                .ingress
                .insert("__google_raw_system_instruction".into(), system.clone());
        }
        assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
        assert_eq!(request.items.len(), 2);
        assert_eq!(
            request.items[0].role,
            stravia_runtime_contract::protocol::ir::Role::Developer
        );
        let body = pair.encode_request(request).unwrap().body;
        assert!(!body.to_string().contains("__stravia_inline_instruction"));
        assert_eq!(body.get("systemInstruction"), raw.as_ref());
        assert_eq!(
            body["contents"],
            json!([
                {"role":"user","parts":[{"text":"<system-reminder>hook</system-reminder>"}]},
                {"role":"user","parts":[{"text":"next"}]}
            ])
        );
    }
}

#[test]
fn protected_reasoning_rejects_mixed_inline_instructions_before_lossy_replay() {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};

    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: None,
        issued: Vec::new(),
    };
    for role in [Role::System, Role::Developer] {
        let mut hook = AiItem::output_text("hook");
        hook.role = role;
        let mut user = AiItem::output_text("start");
        user.role = Role::User;
        let mut request = AiRequest::new(
            "model",
            vec![user, hook, AiItem::thinking("", Some("foreign".into()))],
        );
        for hidden in [
            ContentBlock::Thinking {
                thinking: "private".into(),
                signature: None,
            },
            ContentBlock::RedactedThinking {
                data: "opaque".into(),
            },
        ] {
            let mut mixed = request.clone();
            mixed.items[1].content = MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "hook".to_owned().into(),
                    cache_control: None,
                },
                hidden,
            ]);
            for endpoint in [
                OPEN_RESPONSES_2026_04_24,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            ] {
                let target = ThinkingSource {
                    protocol: Some(endpoint.into()),
                    ..source.clone()
                };
                assert_eq!(
                    prepare_protected_reasoning(&mut mixed, &target, None),
                    Err("Inline instructions require plain text")
                );
            }
        }
        assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
        assert_eq!(request.items.len(), 2);
        assert_eq!(request.items[1].role, role);
    }
}

#[test]
fn protected_reasoning_filters_before_dispatch_and_is_idempotent() {
    let source = ThinkingSource {
        namespace: "target-namespace".into(),
        protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
        actual_model: "target-model".into(),
        target_id: "target-id".into(),
        authority: Some("deployment-a".into()),
        issued: Vec::new(),
    };
    let mut verified = AiItem::thinking("own reasoning", Some("own-signature".into()));
    verified.role = stravia_runtime_contract::protocol::ir::Role::Assistant;
    source.stamp_item(&mut verified);
    let mut unknown = AiItem::thinking("client reasoning", Some("client-signature".into()));
    unknown.role = stravia_runtime_contract::protocol::ir::Role::Assistant;
    let signatures = |request: &AiRequest| {
        request
            .items
            .iter()
            .filter_map(|item| item.thinking_ref().and_then(|(_, signature)| signature))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut request = AiRequest::new("model", vec![verified.clone(), unknown]);
    assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
    assert_eq!(signatures(&request), vec!["own-signature"]);
    assert!(!prepare_protected_reasoning(&mut request, &source, None).unwrap());
    assert_eq!(signatures(&request), vec!["own-signature"]);
    let mut request = AiRequest::new("model", vec![verified]);
    assert!(!prepare_protected_reasoning(&mut request, &source, None).unwrap());
    assert_eq!(signatures(&request), vec!["own-signature"]);
}

#[test]
fn reasoning_removal_projects_duplicate_boundary_gaps_without_collapsing_ids() {
    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: Some("authority".into()),
        issued: Vec::new(),
    };
    let mut removed = AiItem::thinking("", Some("foreign".into()));
    removed.role = stravia_runtime_contract::protocol::ir::Role::Assistant;
    let duplicate = AiItem::output_text("same");
    let mut request = AiRequest::new("model", vec![duplicate.clone(), removed, duplicate]);
    let mut boundaries = crate::generation_chain::AttemptBoundaries::from_test_entries(
        "window",
        "end",
        &[("before", 1), ("after", 2), ("end", 3)],
    );
    assert!(prepare_protected_reasoning(&mut request, &source, Some(&mut boundaries)).unwrap());
    assert_eq!(request.items.len(), 2);
    assert_eq!(
        boundaries.active_entries(),
        Some(vec![
            ("before".into(), 1),
            ("after".into(), 1),
            ("end".into(), 2),
        ])
    );
}

#[test]
fn protected_reasoning_requires_per_payload_proof_even_for_legacy_items() {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};
    let source = ThinkingSource {
        namespace: "current".into(),
        protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: Some("current-authority".into()),
        issued: Vec::new(),
    };
    let foreign = ThinkingSource {
        protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
        authority: Some("foreign-authority".into()),
        ..source.clone()
    };
    let mut item = AiItem::thinking("own", Some("own-signature".into()));
    item.role = Role::Assistant;
    source.stamp_item(&mut item);
    let MessageContent::Blocks(blocks) = &mut item.content else {
        panic!("blocks");
    };
    blocks.push(ContentBlock::Thinking {
        thinking: "inserted".into(),
        signature: Some("inserted-signature".into()),
    });
    let mut external = AiItem::thinking("external", Some("external-signature".into()));
    external.role = Role::Assistant;
    foreign.stamp_item(&mut external);
    let MessageContent::Blocks(blocks) = &item.content else {
        panic!("blocks");
    };
    assert_eq!(
        source.provenance(&item, &blocks[0]),
        ThinkingProvenance::Own
    );
    assert_eq!(
        source.provenance(&item, &blocks[1]),
        ThinkingProvenance::Unknown
    );
    let mut legacy = item.clone();
    let mut legacy_source = ThinkingSource::from_item(&legacy).unwrap();
    legacy_source.issued.clear();
    legacy
        .meta
        .as_mut()
        .unwrap()
        .insert_graph_extension(
            "__stravia_thinking_source",
            serde_json::to_value(legacy_source).unwrap(),
        )
        .unwrap();
    assert_eq!(
        source.provenance(&legacy, &blocks[1]),
        ThinkingProvenance::Unknown
    );
    let mut request = AiRequest::new("model", vec![item, external]);
    assert!(prepare_protected_reasoning(&mut request, &source, None).unwrap());
    let MessageContent::Blocks(blocks) = &request.items[0].content else {
        panic!("blocks");
    };
    assert!(
        matches!(&blocks[0], ContentBlock::Thinking { signature: Some(signature), .. } if signature == "own-signature")
    );
    assert!(
        matches!(&blocks[1], ContentBlock::Thinking { thinking, signature: None } if thinking == "inserted")
    );
    assert_eq!(request.items[1].thinking_ref(), Some(("external", None)));
}

#[tokio::test]
async fn gemini_client_prefix_does_not_authorize_imported_thoughts_or_change_stripped_ordinals() {
    use crate::generation_chain::GenerationSource;
    use serde_json::json;
    use stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder;
    use stravia_runtime_contract::protocol::ir::vendor_ext::STRIPPED_THINKING_ORDINALS;
    use stravia_runtime_contract::protocol::ir::{AiResponse, ContentBlock, MessageContent};

    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: Some("own".into()),
        issued: Vec::new(),
    };
    let chain = crate::generation_chain::test_chain().await;
    let owner = stravia_runtime_contract::Principal::new("gemini-import");
    let mut contents = vec![
        json!({"role":"user","parts":[{"text":"start"}]}),
        json!({"role":"model","parts":[
            {"text":"unsigned","thought":true},
            {"text":"external","thought":true,"thoughtSignature":"foreign"},
            {"text":"late ","thought":true},
            {"text":"plan","thought":true},
            {"text":"","thought":true,"thoughtSignature":"unverified"}
        ]}),
        json!({"role":"user","parts":[{"text":"question"}]}),
    ];
    let decode = |contents: &[serde_json::Value]| {
        GoogleDecoder
            .decode_with_model(json!({"contents":contents}), "model", true)
            .unwrap()
    };
    let assert_execution = |request: &AiRequest| {
        let mut outbound = request.clone();
        let MessageContent::Blocks(blocks) = &outbound.items[1].content else {
            panic!("model blocks")
        };
        assert_eq!(blocks.len(), 5);
        assert!(
            matches!(&blocks[4], ContentBlock::Thinking { thinking, signature: Some(sig) } if thinking.is_empty() && sig == "unverified")
        );
        assert!(prepare_protected_reasoning(&mut outbound, &source, None).unwrap());
        assert_eq!(
            outbound.meta.vendor.egress[STRIPPED_THINKING_ORDINALS],
            json!([1])
        );
        let MessageContent::Blocks(blocks) = &outbound.items[1].content else {
            panic!("model blocks")
        };
        let readable: Vec<_> = blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Thinking {
                    thinking,
                    signature: None,
                } => thinking.as_str(),
                _ => panic!("unexpected protected block"),
            })
            .collect();
        assert_eq!(readable, ["unsigned", "external", "late ", "plan"]);
    };
    let imported = decode(&contents);
    let mut wire = json!(imported);
    assert!(wire["meta"].get("gemini_thought_joins").is_none());
    wire["meta"]["gemini_thought_joins"] = json!([[1, 1]]);
    let from_wire: AiRequest = serde_json::from_value(wire).unwrap();
    assert!(from_wire.meta.gemini_thought_joins.is_empty());
    let mut root = chain.begin(owner.clone(), imported).await.unwrap();
    assert!(root.parent_id().is_none());
    assert_execution(root.request());
    let mut response = AiResponse::new("upstream", "model");
    response.push_output_text("answer");
    assert!(root.stage(
        &mut response,
        &GenerationSource::Target(source.clone()),
        None
    ));
    root.persist().await.unwrap();
    contents.push(json!({"role":"model","parts":[{"text":"answer"}]}));
    contents.push(json!({"role":"user","parts":[{"text":"continue"}]}));
    let resumed = chain.begin(owner, decode(&contents)).await.unwrap();
    assert_eq!(resumed.parent_id(), Some(root.id()));
    assert_execution(resumed.request());
}

#[test]
fn protected_reasoning_separates_chat_plaintext_from_restored_native_thinking() {
    use stravia_runtime_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let gemini = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let chat = OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let source = ThinkingSource {
        namespace: "target".into(),
        protocol: Some(gemini.into()),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: Some("own".into()),
        issued: Vec::new(),
    };
    let foreign = ThinkingSource {
        protocol: Some(chat.into()),
        authority: Some("foreign".into()),
        ..source.clone()
    };
    let mut request = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(chat, gemini)
        .unwrap()
        .decode_request(serde_json::json!({"model":"model","messages":[
            {"role":"assistant","reasoning_content":"imported","content":""},
            {"role":"user","content":"next"}
        ]}))
        .unwrap();
    let mut native = AiItem::thinking("native", None);
    source.stamp_item(&mut native);
    let mut carrier = AiItem::thinking("", Some("late".into()));
    source.stamp_item(&mut carrier);
    request
        .items
        .splice(1..1, [native, AiItem::output_text("answer"), carrier]);
    for restored in [false, true] {
        let mut replay = request.clone();
        if restored {
            foreign.stamp_item(&mut replay.items[0]);
            replay.meta.source_protocol = Some(gemini);
        }
        assert!(prepare_protected_reasoning(&mut replay, &source, None).unwrap());
        assert!(!prepare_protected_reasoning(&mut replay, &source, None).unwrap());
        let (summary, content, cipher) = replay.items[0].reasoning_ref().unwrap();
        assert!(summary.is_empty() && cipher.is_none());
        assert_eq!(content, ["imported"]);
        assert_eq!(replay.items[1].thinking_ref(), Some(("native", None)));
        assert_eq!(replay.items[3].thinking_ref(), Some(("", Some("late"))));
    }
}

#[test]
fn thinking_authority_changes_only_with_signing_scope() {
    let provider = stravia_vendor_sdk::ProviderSnapshot {
        provider_id: "provider".into(),
        channel: "default".into(),
        base_url: "https://api.example.test".into(),
        protocol: ANTHROPIC_MESSAGES_2023_06_01.to_string(),
        options: Default::default(),
        credentials: [("api_key".to_string(), serde_json::json!("key-a"))].into(),
        model: None,
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: Default::default(),
    };
    let anthropic = ANTHROPIC_MESSAGES_2023_06_01.to_string();
    let base = thinking_authority("vendor", &anthropic, &provider, None, "model-a");

    assert_ne!(
        thinking_authority("other-vendor", &anthropic, &provider, None, "model-a"),
        base
    );
    let mut other_channel = provider.clone();
    other_channel.channel = "another".into();
    assert_ne!(
        thinking_authority("vendor", &anthropic, &other_channel, None, "model-a"),
        base
    );
    let mut rewired = provider.clone();
    rewired.provider_id = "other-provider".into();
    rewired
        .options
        .insert("zdr".into(), serde_json::json!(true));
    assert_eq!(
        thinking_authority("vendor", &anthropic, &rewired, None, "model-b"),
        base
    );

    let mut moved = provider.clone();
    moved.base_url = "https://other.example.test".into();
    assert_ne!(
        thinking_authority("vendor", &anthropic, &moved, None, "model-a"),
        base
    );
    let mut rekeyed = provider.clone();
    rekeyed
        .credentials
        .insert("api_key".into(), serde_json::json!("key-b"));
    assert_ne!(
        thinking_authority("vendor", &anthropic, &rekeyed, None, "model-a"),
        base
    );
    assert_ne!(
        thinking_authority(
            "vendor",
            &anthropic,
            &provider,
            Some("connection"),
            "model-a"
        ),
        base
    );

    let gemini = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string();
    assert_ne!(
        thinking_authority("vendor", &gemini, &provider, None, "model-a"),
        thinking_authority("vendor", &gemini, &provider, None, "model-b")
    );
    let private = |snapshot: &_, model: &str| {
        thinking_authority("vendor", "private/v1", snapshot, Some("connection"), model)
    };
    assert_eq!(private(&provider, "a"), private(&rewired, "a"));
    assert_ne!(private(&provider, "a"), private(&provider, "b"));
}

fn armed_deadline_guard(
    state: &RoutePolicyState,
    deadline: Deadline,
    upstream_state: bool,
) -> AttemptDeadlineGuard {
    AttemptDeadlineGuard {
        state: state.clone(),
        target_key: "provider:model".into(),
        epoch: 0,
        retry_budget: 0,
        cooldown_ms: 120_000,
        deadline,
        upstream_state: Arc::new(AtomicU8::new(if upstream_state {
            UPSTREAM_STARTED
        } else {
            UPSTREAM_NOT_STARTED
        })),
        armed: true,
    }
}

#[tokio::test]
async fn expired_armed_guard_records_an_upstream_failure() {
    let state = RoutePolicyState::default();
    let deadline = Deadline::from_now(Duration::from_millis(20));
    let pending = {
        let state = state.clone();
        let deadline = deadline.clone();
        async move {
            let _guard = armed_deadline_guard(&state, deadline, true);
            std::future::pending::<()>().await
        }
    };
    while !deadline.is_exceeded() {
        tokio::task::yield_now().await;
    }
    let _ = tokio::time::timeout(Duration::from_millis(50), pending).await;
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::CoolingDown
    );
}

#[tokio::test]
async fn expired_live_driver_drop_cools_target_for_next_selection() {
    let state = RoutePolicyState::default();
    let cancellation = stravia_runtime_contract::CancellationToken::new();
    let handle = VendorDriverHandle {
        join: Some(tokio::spawn(std::future::pending::<()>())),
        cancellation: cancellation.clone(),
        publication_completed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        deadline_guard: Some(armed_deadline_guard(
            &state,
            Deadline::fixed(Instant::now() - Duration::from_secs(1)),
            true,
        )),
    };
    drop(handle);
    assert!(cancellation.is_cancelled());
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::CoolingDown
    );
}

#[tokio::test]
async fn dropped_armed_guard_does_not_record_user_cancel() {
    let state = RoutePolicyState::default();
    let pending = {
        let state = state.clone();
        async move {
            let _guard =
                armed_deadline_guard(&state, Deadline::from_now(Duration::from_secs(3600)), true);
            std::future::pending::<()>().await
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(10), pending).await;
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::Available
    );
}

#[test]
fn expired_guard_before_provider_send_does_not_record_failure() {
    let state = RoutePolicyState::default();
    drop(armed_deadline_guard(
        &state,
        Deadline::fixed(Instant::now() - Duration::from_secs(1)),
        false,
    ));
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::Available
    );
}

#[test]
fn expired_local_delivery_keeps_target_available_for_next_selection() {
    let state = RoutePolicyState::default();
    let guard = armed_deadline_guard(
        &state,
        Deadline::fixed(Instant::now() - Duration::from_secs(1)),
        true,
    );
    {
        let _local_work = UpstreamLocalWork::begin(
            &guard.upstream_state,
            Deadline::fixed(Instant::now() - Duration::from_secs(1)),
            &super::AiStreamDelta::UnexpectedEof,
        );
    }
    drop(guard);
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::Available
    );
}

#[test]
fn expired_guard_after_upstream_completion_keeps_target_available_for_next_selection() {
    let state = RoutePolicyState::default();
    let guard = armed_deadline_guard(
        &state,
        Deadline::fixed(Instant::now() - Duration::from_secs(1)),
        true,
    );
    guard.upstream_state.store(
        UPSTREAM_STARTED | UPSTREAM_FINISHED,
        std::sync::atomic::Ordering::Release,
    );
    drop(guard);
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::Available
    );
}

#[test]
fn disarmed_deadline_guard_does_not_record_failure() {
    let state = RoutePolicyState::default();
    let mut guard = armed_deadline_guard(
        &state,
        Deadline::fixed(Instant::now() - Duration::from_secs(1)),
        true,
    );
    guard.disarm();
    drop(guard);
    assert_eq!(
        state.target_status("provider:model").state,
        TargetRuntimeState::Available
    );
}

#[test]
fn invalid_vendor_kind_preserves_diagnostic_message() {
    let failure = super::classify_vendor_kind(
        stravia_vendor_sdk::ErrorKind::Invalid,
        None,
        Some("Antigravity requires trusted lifecycle metadata".into()),
    );
    assert_eq!(failure.error.code, "vendor_request_invalid");
    assert_eq!(failure.error.message, "Vendor operation input was rejected");
    assert_eq!(
        failure.diagnostic.message.as_deref(),
        Some("Antigravity requires trusted lifecycle metadata")
    );
}

#[test]
fn resource_exhausted_plugin_error_preserves_diagnostic_message() {
    let runtime_error = stravia_vendor_runtime::RuntimeError::from_guest(
        stravia_vendor_sdk::ErrorKind::ResourceExhausted,
        "request JSON exceeds host codec request size limit".into(),
        None,
    );
    let failure = super::classify_vendor_error(runtime_error.into());
    assert_eq!(failure.error.code, "vendor_resource_exhausted");
    assert_eq!(
        failure.error.message,
        "Vendor plugin exceeded a resource limit"
    );
    assert_eq!(
        failure.diagnostic.message.as_deref(),
        Some("request JSON exceeds host codec request size limit")
    );
}

#[test]
fn vendor_invalid_request_preserves_upstream_429_diagnostic_and_maps_client_400() {
    let runtime_error = stravia_vendor_runtime::RuntimeError::from_guest(
        stravia_vendor_sdk::ErrorKind::upstream_vendor_invalid_request(),
        "Resource has been exhausted (e.g. check quota).".into(),
        Some(429),
    );
    let failure = super::classify_vendor_error(runtime_error.into());
    assert_eq!(
        failure.rejection,
        Some(super::UpstreamRejection::VendorRequest)
    );
    assert!(failure.is_upstream());
    assert_eq!(failure.error.code, "upstream_invalid_request");
    assert_eq!(failure.error.upstream_status, Some(400));
    assert_eq!(failure.diagnostic.status_code, Some(429));
    assert_eq!(
        failure.diagnostic.message.as_deref(),
        Some("Resource has been exhausted (e.g. check quota).")
    );
    assert!(!super::attempt_failure_retryable(&failure));
}

#[test]
fn policy_rejection_respects_authentication_and_native_error_status() {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind, AiStreamDelta};

    let failure = |status, preserve| {
        super::stream_delta_failure(
            &AiStreamDelta::StreamError {
                error: AiError::new(AiErrorKind::ContentFiltered, "policy rejection")
                    .with_status(status)
                    .with_raw(serde_json::json!({"error":{"code":"cyber_policy"}})),
            },
            preserve,
        )
    };
    let auth = failure(401, false);
    assert_eq!(auth.error.code, "provider_auth_error");
    assert!(!super::request_level_failure(&auth));
    let native = failure(403, true);
    assert_eq!(native.error.upstream_status, Some(403));
    assert_eq!(
        native.error.upstream_body.unwrap()["error"]["code"],
        "cyber_policy"
    );
    let ordinary = failure(403, false);
    assert_eq!(ordinary.diagnostic.status_code, Some(403));
    assert_eq!(ordinary.error.upstream_status, Some(400));
    assert!(!super::attempt_failure_retryable(&ordinary));
}

#[test]
fn attempt_failure_retryable_matches_routing_classification() {
    let invalid_400 = super::AttemptFailure::upstream(
        stravia_runtime_contract::protocol::ir::AiErrorKind::InvalidRequest,
        Some(400),
        "upstream_error",
        "messages.63.content.1.thinking.signature: Field required",
        None,
    );
    assert!(!super::attempt_failure_retryable(&invalid_400));

    let rate_limit_429 = super::AttemptFailure::upstream(
        stravia_runtime_contract::protocol::ir::AiErrorKind::RateLimitError,
        Some(429),
        "upstream_rate_limited",
        "Too Many Requests",
        None,
    );
    assert!(super::attempt_failure_retryable(&rate_limit_429));

    let reroutable = super::AttemptFailure::reroutable("provider_auth_error", "token expired");
    assert!(super::attempt_failure_retryable(&reroutable));

    let terminal = super::AttemptFailure::terminal("invalid_request", "bad input");
    assert!(!super::attempt_failure_retryable(&terminal));
}

#[test]
fn vendor_invalid_request_preserves_upstream_200_prohibited_content_diagnostic_and_maps_client_400()
{
    let message = "The prompt could not be submitted. The prompt contains sensitive words.";
    let runtime_error = stravia_vendor_runtime::RuntimeError::from_guest(
        stravia_vendor_sdk::ErrorKind::upstream_vendor_invalid_request(),
        message.into(),
        Some(200),
    );
    let failure = super::classify_vendor_error(runtime_error.into());
    assert_eq!(
        failure.rejection,
        Some(super::UpstreamRejection::VendorRequest)
    );
    assert!(failure.is_upstream());
    assert_eq!(failure.error.code, "upstream_invalid_request");
    assert_eq!(failure.error.upstream_status, Some(400));
    assert_eq!(failure.diagnostic.status_code, Some(200));
    assert!(!super::is_clean_pre_output_failure(
        &failure,
        &AtomicU8::new(UPSTREAM_STARTED | UPSTREAM_FINISHED)
    ));
    assert_eq!(failure.diagnostic.message.as_deref(), Some(message));
}

#[tokio::test]
async fn prefix_diagnostics_seed_and_emitter_record_real_metrics_and_respect_absent_baselines() {
    use crate::flight_recorder::{DecisionCheckpoint, OperationSink, OperationWireEvent};
    use crate::model_turn::preparer::{
        AttemptPreparationInput, AttemptRequestPreparer, PreparationMetrics,
    };
    use crate::plugin::execution::host_services::PrefixDiagnosticsEmitter;
    use crate::router::cache_affinity::CacheAffinityMatch;
    use std::sync::Mutex;
    use stravia_runtime_contract::Principal;
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24, ProtocolIdentity,
    };
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiRequest, CanonicalPrefixView, ContentBlock, MessageContent, Role,
    };
    use stravia_runtime_contract::thinking_provenance::ThinkingSource;
    use stravia_vendor_sdk::TransportPreference;

    type CapturedCheckpoint = (Option<String>, Option<String>, DecisionCheckpoint);

    #[derive(Default)]
    struct CapturingSink {
        checkpoints: Mutex<Vec<CapturedCheckpoint>>,
    }

    impl OperationSink for CapturingSink {
        fn record_wire(&self, _event: OperationWireEvent) {}

        fn record_checkpoint(
            &self,
            model_turn_id: Option<String>,
            attempt_id: Option<String>,
            checkpoint: DecisionCheckpoint,
        ) {
            self.checkpoints
                .lock()
                .unwrap()
                .push((model_turn_id, attempt_id, checkpoint));
        }

        fn record_error_cause(&self, _cause: crate::flight_recorder::ErrorCause) {}
    }

    struct NoopContinuation;
    #[async_trait::async_trait]
    impl crate::router::ContinuationLookup for NoopContinuation {
        async fn preferred_target(
            &self,
            _principal: &Principal,
            _request: &AiRequest,
        ) -> Option<String> {
            None
        }

        async fn prepare(
            &self,
            _principal: &Principal,
            _target: crate::router::ContinuationTarget<'_>,
            _parent_target: &crate::router::GenerationParentTarget,
            _request: &mut Arc<AiRequest>,
            _fallback: &mut Option<Arc<AiRequest>>,
        ) -> Option<String> {
            None
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = crate::Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("gateway");
    let principal = Principal::new("prefix-diag-owner");

    let foreign_source = ThinkingSource {
        namespace: "other:claude".into(),
        protocol: Some(ANTHROPIC_MESSAGES_2023_06_01.into()),
        actual_model: "claude".into(),
        target_id: "other:claude".into(),
        authority: Some("authority-claude".into()),
        issued: Vec::new(),
    };
    let target_source = ThinkingSource {
        namespace: "openai:gpt-5".into(),
        protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
        actual_model: "gpt-5".into(),
        target_id: "openai:gpt-5".into(),
        authority: Some("authority-openai".into()),
        issued: Vec::new(),
    };
    let mut signed_foreign = AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::Thinking {
            thinking: "SECRET_FOREIGN_THOUGHT_PLAINTEXT".into(),
            signature: Some("sig-foreign".into()),
        }]),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    foreign_source.stamp_item(&mut signed_foreign);
    let mut canonical = Arc::new(AiRequest::new(
        "gpt-5",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text(Arc::new("SECRET_PROMPT_TURN_1".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            signed_foreign,
            AiItem {
                role: Role::System,
                content: MessageContent::Text(Arc::new("SECRET_INLINE_RULE".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            AiItem {
                role: Role::User,
                content: MessageContent::Text(Arc::new("SECRET_PROMPT_TURN_2".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
        ],
    ));
    let prefix_view = CanonicalPrefixView::new(Arc::clone(&canonical));
    let (lineage, ()) =
        crate::generation_chain::TurnLineage::for_generation(&principal, None, None, Vec::new())
            .seal_before_redaction(
                &mut canonical,
                &gateway.compaction,
                &principal,
                async |_| Ok::<(), crate::model_turn::ModelTurnError>(()),
            )
            .await
            .expect("seal lineage");
    let protocol_identity: ProtocolIdentity = OPEN_RESPONSES_2026_04_24.into();
    let metadata_model = crate::provider_models::ProviderModelMetadata::default();
    let prepared = AttemptRequestPreparer::new(AttemptPreparationInput {
        gateway: &gateway,
        continuation: &NoopContinuation,
        principal: &principal,
        canonical_request: &canonical,
        provider_request: Arc::clone(&canonical),
        lineage: &lineage,
        model_turn_id: "turn-e2e-pd",
        target_key: "openai:gpt-5",
        target_provider_id: "openai",
        supplier_id: "openai",
        actual_model: "gpt-5",
        target_namespace: "openai:gpt-5",
        thinking_source: &target_source,
        thinking_level_map: &[],
        canonical_model_metadata: &metadata_model,
        requested_thinking_level: None,
        has_configuration_updates: false,
        ingress: Some(OPEN_RESPONSES_2026_04_24),
        egress: Some(OPEN_RESPONSES_2026_04_24),
        protocol_identity: Some(&protocol_identity),
        protocol_hint: OPEN_RESPONSES_2026_04_24.protocol.as_str(),
        egress_base_url: "https://api.openai.com/v1",
        compact: false,
        use_previous_response_id: false,
        allow_responses_websocket: false,
        transport_preference: TransportPreference::HttpOnly,
        supports_tool_feedback: false,
        tool_feedback_alias: None,
    })
    .prepare()
    .await
    .expect("prepare succeeds");

    // 1. 有可比缓存基线 + 宿主编码降级统计 + 轨迹切换：端到端进入 OperationSink 且幂等只发一次。
    let policy_with_baseline = super::AttemptRoutePolicy {
        state: crate::router::RoutePolicyState::default(),
        context: crate::router::RouteAttemptContext::for_test(),
        epoch: 1,
        probe: false,
        prefix_affinity_source: Some("prefix_cache"),
        cache_affinity_match: Some(CacheAffinityMatch {
            target_key: "openai:gpt-5".into(),
            matched_prefix_units: 2,
            divergence_item_index: Some(2),
        }),
    };
    let seed = super::lifecycle::build_prefix_diagnostics_seed(
        &prefix_view,
        &policy_with_baseline,
        &prepared.metrics,
        crate::plugin::execution::ContinuationFallbackPolicy::default(),
    );
    let sink = Arc::new(CapturingSink::default());
    let emitter = PrefixDiagnosticsEmitter::new(
        sink.clone(),
        Some("turn-e2e-pd".into()),
        Some("att-e2e-pd".into()),
        seed,
        3,
        true,
    );
    // 模拟先 prune_request 降级 1 条、随后 encode_request 返回 0 条：不得覆盖为 Some(0)。
    emitter.record_mid_conv_system_downgraded(1);
    emitter.record_mid_conv_system_downgraded(0);
    emitter.on_transport_started();
    drop(emitter); // Drop 兜底不得重复发射。

    {
        let captured = sink.checkpoints.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0.as_deref(), Some("turn-e2e-pd"));
        assert_eq!(captured[0].1.as_deref(), Some("att-e2e-pd"));
        let serialized = serde_json::to_string(&captured[0].2).expect("serialize");
        assert!(!serialized.contains("SECRET_"));
        match &captured[0].2 {
            DecisionCheckpoint::PrefixDiagnostics {
                controls_hash_prefix,
                total_items,
                matched_prefix_units,
                total_units,
                divergence_item_index,
                affinity_source,
                trajectory_epoch,
                provider_switched,
                protected_reasoning_stripped_count,
                mid_conv_system_downgraded_count,
                configuration_updates_removed_count,
                inline_boundary_preserved,
                continuation_trimmed_items,
            } => {
                assert_eq!(controls_hash_prefix.len(), 16);
                assert!(controls_hash_prefix.chars().all(|c| c.is_ascii_hexdigit()));
                assert_eq!(*total_items, 4);
                assert_eq!(*matched_prefix_units, Some(2));
                assert_eq!(*total_units, 4);
                assert_eq!(*divergence_item_index, Some(2));
                assert_eq!(affinity_source.as_deref(), Some("prefix_cache"));
                assert_eq!(*trajectory_epoch, 3);
                assert!(*provider_switched);
                assert_eq!(*protected_reasoning_stripped_count, 1);
                assert_eq!(*mid_conv_system_downgraded_count, Some(1));
                assert_eq!(*configuration_updates_removed_count, 0);
                assert!(*inline_boundary_preserved);
                assert_eq!(*continuation_trimmed_items, 0);
            }
            other => panic!("expected PrefixDiagnostics checkpoint, got {other:?}"),
        }
    }

    // 2. 无可比基线、未走宿主降级统计：matched_prefix_units / divergence_item_index / mid_conv_system_downgraded_count 均保持 None。
    let policy_no_baseline = super::AttemptRoutePolicy {
        state: crate::router::RoutePolicyState::default(),
        context: crate::router::RouteAttemptContext::for_test(),
        epoch: 1,
        probe: false,
        prefix_affinity_source: None,
        cache_affinity_match: None,
    };
    let seed_no_baseline = super::lifecycle::build_prefix_diagnostics_seed(
        &prefix_view,
        &policy_no_baseline,
        &PreparationMetrics::default(),
        crate::plugin::execution::ContinuationFallbackPolicy::default(),
    );
    let sink_no_baseline = Arc::new(CapturingSink::default());
    {
        // 不显式调用 emit_once，验证 Drop 兜底发射（例如请求在网络发包前中止）。
        let _emitter = PrefixDiagnosticsEmitter::new(
            sink_no_baseline.clone(),
            Some("turn-drop".into()),
            Some("att-drop".into()),
            seed_no_baseline,
            0,
            false,
        );
    }
    {
        let captured_no_baseline = sink_no_baseline.checkpoints.lock().unwrap();
        assert_eq!(captured_no_baseline.len(), 1);
        match &captured_no_baseline[0].2 {
            DecisionCheckpoint::PrefixDiagnostics {
                total_items,
                matched_prefix_units,
                divergence_item_index,
                affinity_source,
                mid_conv_system_downgraded_count,
                ..
            } => {
                assert_eq!(*total_items, 4);
                assert_eq!(*matched_prefix_units, None);
                assert_eq!(*divergence_item_index, None);
                assert_eq!(*affinity_source, None);
                assert_eq!(*mid_conv_system_downgraded_count, None);
            }
            other => panic!("expected PrefixDiagnostics checkpoint, got {other:?}"),
        }
    }

    // 3. 续接回退复用同一 attempt_id（共享 ContinuationFallbackPolicy 单一事实源）：
    //    - 路径 A（未发包预检 ContinuationUnavailable，has_fallback = true）：disarm 后 Drop 不得发旧记录，回退重放只发 1 条 continuation_trimmed_items = 0。
    //    - 路径 B（已发包后上游返回 ContinuationNotFound，has_fallback = true）：延迟守卫阻止传输开始时抢发，disarm 后回退重放只发 1 条。
    let continuation_metrics = PreparationMetrics {
        continuation_used: true,
        continuation_trimmed_items: 3,
        ..PreparationMetrics::default()
    };
    let with_local_fallback =
        crate::plugin::execution::ContinuationFallbackPolicy::new(false, false, true);
    for simulated_sent in [false, true] {
        let sink_fallback = Arc::new(CapturingSink::default());
        {
            let deferred_seed = super::lifecycle::build_prefix_diagnostics_seed(
                &prefix_view,
                &policy_with_baseline,
                &continuation_metrics,
                with_local_fallback,
            );
            let first = PrefixDiagnosticsEmitter::new(
                sink_fallback.clone(),
                Some("turn-cont-fallback".into()),
                Some("att-shared".into()),
                deferred_seed,
                1,
                false,
            );
            if simulated_sent {
                // 即使传输已建立，延迟守卫必须阻止在续接确认生效前抢先发射。
                first.on_transport_started();
                assert!(
                    sink_fallback.checkpoints.lock().unwrap().is_empty(),
                    "deferred continuation attempt must not emit prematurely on transport start"
                );
                first.disarm_if_continuation_retry_eligible(
                    &stravia_vendor_sdk::ErrorKind::ContinuationNotFound,
                );
            } else {
                first.disarm_if_continuation_retry_eligible(
                    &stravia_vendor_sdk::ErrorKind::ContinuationUnavailable,
                );
            }
        }
        assert!(
            sink_fallback.checkpoints.lock().unwrap().is_empty(),
            "disarmed continuation attempt must not emit stale record on drop"
        );

        // 同一 attempt_id 回退全量重放：continuation_trimmed_items 归零，不再具备回退资格。
        let replay_seed = super::lifecycle::build_prefix_diagnostics_seed(
            &prefix_view,
            &policy_with_baseline,
            &PreparationMetrics::default(),
            crate::plugin::execution::ContinuationFallbackPolicy::new(false, true, false),
        );
        let replay = PrefixDiagnosticsEmitter::new(
            sink_fallback.clone(),
            Some("turn-cont-fallback".into()),
            Some("att-shared".into()),
            replay_seed,
            1,
            false,
        );
        replay.on_transport_started();
        drop(replay);

        let emitted = sink_fallback.checkpoints.lock().unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].1.as_deref(), Some("att-shared"));
        match &emitted[0].2 {
            DecisionCheckpoint::PrefixDiagnostics {
                continuation_trimmed_items,
                ..
            } => assert_eq!(*continuation_trimmed_items, 0),
            other => panic!("expected PrefixDiagnostics checkpoint, got {other:?}"),
        }
    }

    // 4. 无本地 fallback（含客户端显式 continuation 与插件内部自管理线程续接，如 Claude Code）：
    //    - ContinuationUnavailable 为终态失败（与 live.rs 一致不回退），绝不 disarm，Drop 必须准确发出 1 条诊断；
    //    - ContinuationNotFound 仍具备同 attempt_id 重放资格，且 compact / 已重放后均禁止再次回退。
    let continuation_without_fallback =
        crate::plugin::execution::ContinuationFallbackPolicy::new(false, false, false);
    assert!(continuation_without_fallback.may_retry_same_attempt());
    assert!(
        !continuation_without_fallback.retry_eligible_for_code("continuation_unavailable"),
        "live.rs must treat ContinuationUnavailable without local fallback as terminal"
    );
    assert!(
        !continuation_without_fallback
            .retry_eligible_for_kind(&stravia_vendor_sdk::ErrorKind::ContinuationUnavailable)
    );
    assert!(continuation_without_fallback.retry_eligible_for_code("continuation_not_found"));
    assert!(
        continuation_without_fallback
            .retry_eligible_for_kind(&stravia_vendor_sdk::ErrorKind::ContinuationNotFound)
    );
    for disabled in [
        crate::plugin::execution::ContinuationFallbackPolicy::new(true, false, true),
        crate::plugin::execution::ContinuationFallbackPolicy::new(false, true, true),
    ] {
        assert!(!disabled.may_retry_same_attempt());
        assert!(!disabled.retry_eligible_for_code("continuation_unavailable"));
        assert!(!disabled.retry_eligible_for_code("continuation_not_found"));
        assert!(
            !disabled
                .retry_eligible_for_kind(&stravia_vendor_sdk::ErrorKind::ContinuationUnavailable)
        );
        assert!(
            !disabled.retry_eligible_for_kind(&stravia_vendor_sdk::ErrorKind::ContinuationNotFound)
        );
    }
    let sink_terminal = Arc::new(CapturingSink::default());
    {
        let seed_terminal = super::lifecycle::build_prefix_diagnostics_seed(
            &prefix_view,
            &policy_with_baseline,
            &PreparationMetrics::default(),
            continuation_without_fallback,
        );
        let emitter = PrefixDiagnosticsEmitter::new(
            sink_terminal.clone(),
            Some("turn-terminal-unavail".into()),
            Some("att-terminal-unavail".into()),
            seed_terminal,
            1,
            false,
        );
        emitter.on_transport_started();
        emitter.disarm_if_continuation_retry_eligible(
            &stravia_vendor_sdk::ErrorKind::ContinuationUnavailable,
        );
    }
    assert_eq!(
        sink_terminal.checkpoints.lock().unwrap().len(),
        1,
        "terminal ContinuationUnavailable without local fallback must still emit 1 PrefixDiagnostics on drop"
    );

    gateway.shutdown().await;
}

#[test]
fn protocol_violation_fails_fast_without_same_target_retry_while_wire_faults_retry() {
    use stravia_runtime_contract::protocol::ir::AiErrorKind;
    use stravia_vendor_runtime::RuntimeError;
    use stravia_vendor_sdk::codec::CodecError;

    // 1. 确定性协议违约：SDK -> RuntimeError -> live 分类为不可重试，
    //    保留上游诊断消息与 502 Bad Gateway 语义，不进入 RetrySame。
    let protocol_codec_err = CodecError {
        code: "model-error".into(),
        message: "protocol violation: Open Responses SSE event name does not match body type"
            .into(),
        model_error_kind: Some(CodecError::PROTOCOL_VIOLATION.into()),
        raw_error: None,
    };
    let plugin_err = protocol_codec_err.into_response_plugin_error();
    let runtime_err = RuntimeError::from_guest(
        plugin_err.kind,
        plugin_err.message,
        plugin_err.upstream_status,
    );
    let protocol_failure = super::classify_vendor_error(runtime_err.into());
    assert!(protocol_failure.is_upstream());
    assert_eq!(
        protocol_failure.rejection,
        Some(super::UpstreamRejection::Protocol)
    );
    assert_eq!(protocol_failure.error.code, "STRAVIA_STREAM_PARSE_ERROR");
    assert_eq!(protocol_failure.error.upstream_status, Some(502));
    assert_eq!(
        protocol_failure.error.upstream_error_kind,
        Some(AiErrorKind::Unknown)
    );
    assert_eq!(
        super::failure_kind(&protocol_failure),
        Some(AiErrorKind::Unknown)
    );
    assert!(
        protocol_failure
            .diagnostic
            .message
            .as_deref()
            .is_some_and(|msg| msg.contains("does not match")),
        "protocol violation must preserve diagnostic message: {:?}",
        protocol_failure.diagnostic.message
    );
    assert!(
        !super::attempt_failure_retryable(&protocol_failure),
        "deterministic protocol violation must not be retryable"
    );

    // 2. 瞬时传输故障（宿主返回 server-error）：保持可重试 ServerError。
    let wire_codec_err = CodecError {
        code: "server-error".into(),
        message:
            "invalid upstream_stream payload: Open Responses SSE ended without a terminal event"
                .into(),
        model_error_kind: None,
        raw_error: None,
    };
    let wire_plugin_err = wire_codec_err.into_response_plugin_error();
    let wire_runtime_err = RuntimeError::from_guest(
        wire_plugin_err.kind,
        wire_plugin_err.message,
        wire_plugin_err.upstream_status,
    );
    let wire_failure = super::classify_vendor_error(wire_runtime_err.into());
    assert_eq!(
        wire_failure.error.upstream_error_kind,
        Some(AiErrorKind::ServerError)
    );
    assert!(
        super::attempt_failure_retryable(&wire_failure),
        "transient EOF wire error must remain retryable"
    );
}
