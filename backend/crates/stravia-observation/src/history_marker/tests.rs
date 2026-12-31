use std::sync::Arc;

use super::*;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::MessageContent;

async fn sqlite_pool() -> sqlx::SqlitePool {
    crate::test_db::migrated_sqlite_pool_unleased()
        .await
        .expect("SQLite pool")
}

async fn sqlite_store() -> Arc<dyn HistoryMarkerStore> {
    Arc::new(SqlHistoryMarkerStore::sqlite(sqlite_pool().await))
}

fn principal(id: &str) -> Principal {
    Principal::new(id)
}

#[tokio::test]
async fn gated_resolution_cleans_private_carriers_and_preserves_protected_blocks() {
    use stravia_runtime_contract::protocol::ir::Role;
    let store = sqlite_store().await;
    let owner = principal("owner");
    let malformed_marker = "before\n<!--sh:broken\npreserved";
    let malformed_projection = "before\n<!--sp:broken\npreserved";
    let mut user = AiItem::output_text(malformed_marker);
    user.role = Role::User;
    let mut request = AiRequest::new(
        "model",
        vec![
            user,
            AiItem::thinking(malformed_marker, Some("signature".into())),
            AiItem::reasoning(
                vec![malformed_projection.into()],
                vec![],
                Some("encrypted".into()),
            ),
        ],
    );
    if request_needs_marker_resolution(&request) {
        resolve_request_markers(store.as_ref(), &owner, &mut request)
            .await
            .unwrap();
    }
    assert!(
        matches!(&request.items[0].content, MessageContent::Text(text) if text.as_str() == malformed_marker)
    );
    assert_eq!(
        request.items[1].thinking_ref(),
        Some((malformed_marker, Some("signature")))
    );
    assert!(matches!(
        request.items[2].reasoning_ref(),
        Some((summary, _, Some("encrypted"))) if summary == [malformed_projection]
    ));

    for item in [
        AiItem::output_text(malformed_marker),
        AiItem::thinking(malformed_projection, None),
        AiItem::reasoning(
            vec![malformed_marker.into()],
            vec![malformed_projection.into()],
            None,
        ),
    ] {
        let mut request = AiRequest::new("model", vec![item]);
        if request_needs_marker_resolution(&request) {
            resolve_request_markers(store.as_ref(), &owner, &mut request)
                .await
                .unwrap();
        }
        let content = serde_json::to_value(&request.items).unwrap().to_string();
        assert!(!content.contains(HISTORY_MARKER_PREFIX));
        assert!(!content.contains(PROJECTION_DELIMITER_PREFIX));
        assert!(content.contains("preserved"));
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "web_search".into(),
        arguments: r#"{"query":"rust"}"#.into(),
        format: Default::default(),
    }
}

async fn assert_store_contract(store: Arc<dyn HistoryMarkerStore>) {
    let owner = principal("owner");
    let stranger = principal("stranger");
    let marker = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web-search".into(),
                call: call("call-1"),
                activity: "Searching the web".into(),
                execution_limit: Duration::from_secs(30),
            },
        )
        .await
        .expect("platform marker");

    assert!(
        store
            .resolve(&stranger, &marker.reference)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .claim_execution(
                &owner,
                &marker.reference,
                "worker-a",
                Duration::from_secs(5)
            )
            .await
            .unwrap(),
        ClaimOutcome::Claimed
    );
    assert_eq!(
        store
            .claim_execution(
                &owner,
                &marker.reference,
                "worker-b",
                Duration::from_secs(5)
            )
            .await
            .unwrap(),
        ClaimOutcome::Busy
    );

    let segment = HiddenHistorySegment::Platform {
        call: call("call-1"),
        result: ContentBlock::ToolResult {
            content_kind: Some(stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json),
            tool_use_id: "call-1".into(),
            content: serde_json::json!({"answer": "stable"}),
            is_error: Some(false),
            cache_control: None,
        },
    };
    store
        .finish_execution(
            &owner,
            &marker.reference,
            "worker-a",
            PlatformExecutionState::Completed,
            segment,
        )
        .await
        .expect("terminal result");
    store
        .finish_execution(
            &owner,
            &marker.reference,
            "worker-a",
            PlatformExecutionState::Completed,
            HiddenHistorySegment::Platform {
                call: call("call-1"),
                result: ContentBlock::ToolResult {
                    content_kind: Some(
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    ),
                    tool_use_id: "call-1".into(),
                    content: serde_json::json!({"answer": "stable"}),
                    is_error: Some(false),
                    cache_control: None,
                },
            },
        )
        .await
        .expect("identical terminal write is idempotent");
    let resolved = store
        .wait_terminal(&owner, &marker.reference)
        .await
        .unwrap()
        .expect("resolved marker");
    assert_eq!(
        resolved.execution_state,
        Some(PlatformExecutionState::Completed)
    );
    assert!(matches!(
        resolved.segment,
        Some(HiddenHistorySegment::Platform { .. })
    ));

    // Identical array shapes can be JSON, typed blocks, or ambiguous legacy data.
    // Persisted semantics, not shape or Platform provenance, decide how to read them.
    for content_kind in [
        Some(stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json),
        Some(stravia_runtime_contract::protocol::ir::ToolResultContentKind::ContentBlocks),
        None,
    ] {
        let mut payload = serde_json::json!({
            "type": "tool_result",
            "tool_use_id": "semantic-call",
            "content": [{"type": "text", "text": "secret", "value": "business data"}],
            "is_error": false
        });
        if let Some(kind) = content_kind {
            payload["content_kind"] = serde_json::to_value(kind).unwrap();
        }
        let result: ContentBlock = serde_json::from_value(payload).unwrap();
        let marker = store
            .create_platform(
                &owner,
                PlatformMarkerInput {
                    tool_id: "semantic-tool".into(),
                    call: call("semantic-call"),
                    activity: "Reading data".into(),
                    execution_limit: Duration::from_secs(30),
                },
            )
            .await
            .unwrap();
        store
            .claim_execution(&owner, &marker.reference, "worker", Duration::from_secs(30))
            .await
            .unwrap();
        store
            .finish_execution(
                &owner,
                &marker.reference,
                "worker",
                PlatformExecutionState::Completed,
                HiddenHistorySegment::Platform {
                    call: call("semantic-call"),
                    result: result.clone(),
                },
            )
            .await
            .unwrap();
        store
            .publish(&owner, std::slice::from_ref(&marker.reference))
            .await
            .unwrap();
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::output_text(render_history_marker(&marker))],
        );
        resolve_request_markers(store.as_ref(), &owner, &mut request)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&request.items[1].content).unwrap(),
            serde_json::to_value(MessageContent::Blocks(vec![result])).unwrap()
        );
    }
}

// The public resolved marker intentionally omits TTL metadata. These snapshots
// observe retention/rollback only; marker creation and accessibility use the store API.
#[tokio::test]
async fn sqlite_history_marker_store_contract() {
    assert_store_contract(sqlite_store().await).await;
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_history_marker_store_contract() -> anyhow::Result<()> {
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    assert_store_contract(Arc::new(SqlHistoryMarkerStore::postgres(pool))).await;
    db.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_claim_is_atomic_across_store_instances() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_db::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    let first: Arc<dyn HistoryMarkerStore> = Arc::new(SqlHistoryMarkerStore::sqlite(pool.clone()));
    let second: Arc<dyn HistoryMarkerStore> = Arc::new(SqlHistoryMarkerStore::sqlite(pool));
    let owner = principal("owner");
    let marker = first
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web-search".into(),
                call: call("call-atomic"),
                activity: "Searching the web".into(),
                execution_limit: Duration::from_secs(30),
            },
        )
        .await
        .unwrap();

    let (left, right) = tokio::join!(
        first.claim_execution(
            &owner,
            &marker.reference,
            "worker-a",
            Duration::from_secs(5)
        ),
        second.claim_execution(
            &owner,
            &marker.reference,
            "worker-b",
            Duration::from_secs(5)
        )
    );
    let outcomes = [left.unwrap(), right.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == ClaimOutcome::Claimed)
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == ClaimOutcome::Busy)
            .count(),
        1
    );
}

#[tokio::test]
async fn sqlite_deadline_and_lost_lease_become_distinct_terminal_errors() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let deadline = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web-search".into(),
                call: call("deadline"),
                activity: "Searching the web".into(),
                execution_limit: Duration::from_millis(1),
            },
        )
        .await
        .unwrap();
    assert!(
        store
            .resolve(&owner, &deadline.reference)
            .await
            .unwrap()
            .unwrap()
            .execution_deadline_unix_ms
            .is_some()
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    let deadline = store
        .resolve(&owner, &deadline.reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deadline.execution_state,
        Some(PlatformExecutionState::Failed)
    );

    let interrupted = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web-search".into(),
                call: call("interrupted"),
                activity: "Searching the web".into(),
                execution_limit: Duration::from_secs(10),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_execution(
                &owner,
                &interrupted.reference,
                "worker",
                Duration::from_millis(1),
            )
            .await
            .unwrap(),
        ClaimOutcome::Claimed
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    let interrupted = store
        .resolve(&owner, &interrupted.reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        interrupted.execution_state,
        Some(PlatformExecutionState::Interrupted)
    );
    assert_eq!(
        store
            .claim_execution(
                &owner,
                &interrupted.marker.reference,
                "replacement",
                Duration::from_secs(1),
            )
            .await
            .unwrap(),
        ClaimOutcome::Terminal
    );
    assert!(matches!(
        store
            .finish_execution(
                &owner,
                &interrupted.marker.reference,
                "worker",
                PlatformExecutionState::Completed,
                HiddenHistorySegment::Platform {
                    call: call("interrupted"),
                    result: ContentBlock::ToolResult {
                        content_kind: Some(
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json
                        ),
                        tool_use_id: "interrupted".into(),
                        content: serde_json::json!("late"),
                        is_error: Some(false),
                        cache_control: None,
                    },
                },
            )
            .await,
        Err(HistoryMarkerError::TerminalConflict)
    ));
}

#[tokio::test]
async fn missing_markers_keep_the_tool_continuation_boundary_and_order() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let missing = |reference| {
        AiItem::reasoning(
            vec![],
            vec![],
            Some(render_history_marker_reference(reference)),
        )
    };
    let writer = AiRequest::new(
        "model",
        vec![
            AiItem::output_text("prefix"),
            missing("abcdefghijklmnopqrstuvwxyzab"),
            missing("bcdefghijklmnopqrstuvwxyzabc"),
            AiItem::function_call(call("read")),
            AiItem::function_call_output("read", serde_json::json!("result")),
        ],
    );
    let mut model = writer.clone();
    let (resolution, projection) = MarkerProjection::resolve(store.as_ref(), &owner, &mut model)
        .await
        .unwrap();
    let model = Arc::new(model);
    let persisted = projection.client_shaped_request(Arc::clone(&model), &writer);
    for (source_gap, &model_gap) in resolution.source_item_gaps.iter().enumerate() {
        let (view, gap) = projection
            .client_shaped_request_with_boundary(Arc::clone(&model), &writer, model_gap, source_gap)
            .expect("tool result boundary must project into the persisted writer view");
        assert_eq!(gap, source_gap);
        assert!(
            stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                &view.items,
                &persisted.items,
            )
        );
    }
    assert!(
        stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
            &persisted.items,
            &writer.items,
        )
    );
}

#[tokio::test]
async fn missing_marker_positions_follow_hook_edits_and_keep_visible_fragments() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let reference = "abcdefghijklmnopqrstuvwxyzab";
    let marker = render_history_marker_reference(reference);
    let writer = AiRequest::new(
        "model",
        vec![
            AiItem::thinking(format!("left{marker}right"), None),
            AiItem::output_text("tail"),
        ],
    );
    let mut model = writer.clone();
    let (_, mut projection) = MarkerProjection::resolve(store.as_ref(), &owner, &mut model)
        .await
        .unwrap();
    model.items.insert(0, AiItem::output_text("hook summary"));
    projection.project_gaps(|span| Some(span.start + 1..span.end + 1));
    let model = Arc::new(model);
    let (view, gap) = projection
        .client_shaped_request_with_boundary(Arc::clone(&model), &writer, 3, 1)
        .unwrap();
    assert_eq!(gap, 4);
    assert_eq!(view.items[0].output_text_ref(), Some("hook summary"));
    assert_eq!(view.items[1].thinking_ref(), Some(("left", None)));
    assert_eq!(view.items[2].thinking_ref(), Some((marker.as_str(), None)));
    assert_eq!(view.items[3].thinking_ref(), Some(("right", None)));
    assert_eq!(view.items[gap].output_text_ref(), Some("tail"));
    projection.project_gaps(|_| None);
    let replaced = projection.client_shaped_request(model, &writer);
    assert!(history_marker_references(&replaced.items).is_empty());
}

#[tokio::test]
async fn missing_preview_collapses_only_when_intact_and_cannot_overwrite_compacted_history() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let reference = "abcdefghijklmnopqrstuvwxyzab";
    let writer = AiRequest::new(
        "model",
        vec![
            AiItem::output_text("old"),
            AiItem::reasoning(
                vec!["summary".into()],
                vec!["detail".into()],
                Some(render_history_marker_reference(reference)),
            ),
            AiItem::output_text("keep"),
            AiItem::output_text("suffix"),
        ],
    );
    let mut model = writer.clone();
    let (_, mut projection) = MarkerProjection::resolve(store.as_ref(), &owner, &mut model)
        .await
        .unwrap();
    model.items[4] = AiItem::output_text("new suffix");
    let model = Arc::new(model);
    assert!(
        projection
            .client_shaped_request_with_boundary(Arc::clone(&model), &writer, 2, 1)
            .is_none()
    );
    let (view, gap, gaps) = projection
        .writer_history(Arc::clone(&model), &writer, 3, 2)
        .unwrap();
    assert_eq!(gap, 2);
    assert_eq!(gaps, [0, 1, 3, 4, 5]);
    assert!(
        matches!(view.items[1].reasoning_ref(), Some((summary, content, Some(_))) if summary == ["summary"] && content == ["detail"])
    );
    assert_eq!(view.items[3].output_text_ref(), Some("new suffix"));
    let mut compact = Arc::unwrap_or_clone(model);
    compact.items.drain(..3);
    compact.items.push(AiItem::output_text("latest"));
    projection.trim_prefix(3);
    let view = projection.client_shaped_request(Arc::new(compact), &writer);
    assert_eq!(view.items[0].output_text_ref(), Some("keep"));
    assert_eq!(view.items[2].output_text_ref(), Some("latest"));
    assert!(history_marker_references(&view.items).is_empty());
}

#[tokio::test]
async fn hook_removal_does_not_reinsert_a_previously_resolved_marker() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "removed".into(),
                    signature: None,
                },
                activity: "Thinking".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let writer = AiRequest::new(
        "model",
        vec![
            AiItem::thinking(render_history_marker(&marker), None),
            AiItem::output_text("visible"),
        ],
    );
    let mut model = writer.clone();
    let (resolution, projection) = MarkerProjection::resolve(store.as_ref(), &owner, &mut model)
        .await
        .unwrap();
    assert_eq!(resolution.restored_thinking_segments, 1);
    model.items.remove(0);
    let view = projection.client_shaped_request(Arc::new(model), &writer);
    assert!(history_marker_references(&view.items).is_empty());
    assert_eq!(view.items[0].output_text_ref(), Some("visible"));
}

#[tokio::test]
async fn resolver_maps_identity_empty_expansions_and_storage_errors() {
    let pool = sqlite_pool().await;
    let store = SqlHistoryMarkerStore::sqlite(pool.clone());
    let owner = principal("owner");

    let mut empty = AiRequest::new("model", vec![]);
    let summary = resolve_request_markers(&store, &owner, &mut empty)
        .await
        .unwrap();
    assert_eq!(summary.source_item_gaps, vec![0]);

    let mut ordinary = AiRequest::new(
        "model",
        vec![AiItem::output_text("same"), AiItem::output_text("same")],
    );
    let summary = resolve_request_markers(&store, &owner, &mut ordinary)
        .await
        .unwrap();
    assert_eq!(summary.source_item_gaps, vec![0, 1, 2]);

    let unknown = HistoryMarker {
        reference: "ffffffffffffffffffffffffffff".into(),
        kind: HistoryMarkerKind::Thinking,
        activity: "Unknown".into(),
    };
    let mut removed = AiRequest::new(
        "model",
        vec![
            AiItem::output_text(render_history_marker(&unknown)),
            AiItem::output_text("after"),
        ],
    );
    let summary = resolve_request_markers(&store, &owner, &mut removed)
        .await
        .unwrap();
    assert_eq!(summary.source_item_gaps, vec![0, 0, 1]);
    assert_eq!(removed.items[0].output_text_ref(), Some("after"));

    pool.close().await;
    let mut failing = AiRequest::new(
        "model",
        vec![AiItem::output_text(render_history_marker(&unknown))],
    );
    assert!(matches!(
        resolve_request_markers(&store, &owner, &mut failing).await,
        Err(HistoryMarkerError::Storage(_))
    ));
}

#[tokio::test]
async fn resolver_restores_trailing_marker_at_its_exact_position_and_preserves_edits() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let rendered = render_history_marker(&marker);
    let mut request = AiRequest::new(
        "model",
        vec![
            AiItem::output_text(format!("client edit\n{rendered}")),
            AiItem::output_text(rendered),
            AiItem::function_call(call("public-call")),
        ],
    );

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 1);
    assert_eq!(summary.source_item_gaps, vec![0, 2, 2, 3]);
    assert_eq!(request.items.len(), 3);
    assert_eq!(request.items[0].output_text_ref(), Some("client edit\n"));
    assert!(matches!(
        &request.items[1].content,
        MessageContent::Blocks(blocks)
            if matches!(
                blocks.as_slice(),
                [ContentBlock::Thinking {
                    thinking,
                    signature: Some(signature),
                }] if thinking == "authoritative" && signature == "opaque-signature"
            )
    ));
    assert_eq!(
        request.items[2]
            .function_call_ref()
            .map(|call| call.id.as_str()),
        Some("public-call")
    );
}

#[tokio::test]
async fn resolver_collapses_legacy_marker_item_duplicate_without_losing_public_call() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let mut marked = AiItem::output_text(format!("{}public", render_history_marker(&marker)));
    marked.tool_calls = Some(vec![call("public-call")]);
    let mut duplicate = AiItem::output_text("public");
    duplicate.tool_calls = Some(vec![call("public-call")]);
    let mut request = AiRequest::new(
        "model",
        vec![
            marked,
            duplicate,
            AiItem::function_call_output("public-call", serde_json::Value::String("result".into())),
        ],
    );

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.source_item_gaps, vec![0, 3, 3, 4]);
    assert_eq!(
        request
            .items
            .iter()
            .flat_map(|item| item.tool_calls.iter().flatten())
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>(),
        vec!["public-call"]
    );
    assert_eq!(
        request
            .items
            .iter()
            .filter_map(|item| item.tool_call_id.as_deref())
            .collect::<Vec<_>>(),
        vec!["public-call"]
    );
}

#[tokio::test]
async fn resolver_removes_unknown_and_unauthorized_private_markers() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let stranger = principal("stranger");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::RedactedThinking {
                    data: "private".into(),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let unknown = HistoryMarker {
        reference: "ffffffffffffffffffffffffffff".into(),
        kind: HistoryMarkerKind::Thinking,
        activity: "Preserving protected reasoning".into(),
    };
    let mut request = AiRequest::new(
        "model",
        vec![AiItem::output_text(format!(
            "{}\n{}",
            render_history_marker(&marker),
            render_history_marker(&unknown)
        ))],
    );

    let summary = resolve_request_markers(store.as_ref(), &stranger, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_platform_segments, 0);
    assert_eq!(summary.restored_thinking_segments, 0);
    assert!(request.items.is_empty());
}

#[tokio::test]
async fn resolver_restores_projected_text_and_platform_segment_at_exact_marker_position() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web-search".into(),
                call: call("call-ordered"),
                activity: "Searching the web".into(),
                execution_limit: Duration::from_secs(30),
            },
        )
        .await
        .unwrap();
    store
        .claim_execution(&owner, &marker.reference, "worker", Duration::from_secs(30))
        .await
        .unwrap();
    store
        .finish_execution(
            &owner,
            &marker.reference,
            "worker",
            PlatformExecutionState::Completed,
            HiddenHistorySegment::Platform {
                call: call("call-ordered"),
                result: ContentBlock::ToolResult {
                    content_kind: Some(
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    ),
                    tool_use_id: "call-ordered".into(),
                    content: serde_json::json!({"answer": "stable"}),
                    is_error: Some(false),
                    cache_control: None,
                },
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();

    let projected = format!(
        "R1{}{}R2",
        render_text_projection_span(&marker.reference, 0, "C1"),
        render_history_marker(&marker)
    );
    let mut request = AiRequest::new(
        "model",
        vec![AiItem::thinking(projected, None), AiItem::output_text("C2")],
    );

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_platform_segments, 1);
    assert_eq!(summary.source_item_gaps, vec![0, 5, 6]);
    assert_eq!(request.items.len(), 6);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("R1", None))
    ));
    assert_eq!(request.items[1].output_text_ref(), Some("C1"));
    assert_eq!(
        request.items[2]
            .function_call_ref()
            .map(|call| call.id.as_str()),
        Some("call-ordered")
    );
    assert_eq!(
        request.items[3].tool_call_id.as_deref(),
        Some("call-ordered")
    );
    assert!(matches!(
        request.items[4].thinking_ref(),
        Some(("R2", None))
    ));
    assert_eq!(request.items[5].output_text_ref(), Some("C2"));
}

#[tokio::test]
async fn resolver_replaces_protected_preview_with_authoritative_thinking() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let projected = format!(
        "{}{}",
        render_preview_projection_span(&marker.reference, 0, "visible preview"),
        render_history_marker(&marker)
    );
    let mut request = AiRequest::new("model", vec![AiItem::thinking(projected, None)]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 1);
    assert_eq!(request.items.len(), 1);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("authoritative", Some("opaque-signature")))
    ));
}

#[tokio::test]
async fn resolver_treats_content_preview_as_display_only_while_marker_remains() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative R2".into(),
                    signature: None,
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let edited_preview =
        render_preview_projection_span(&marker.reference, 0, "\n> client-edited preview\n");
    let mut request = AiRequest::new(
        "model",
        vec![
            AiItem::output_text("C1"),
            AiItem::output_text(format!(
                "{edited_preview}{}",
                render_history_marker(&marker)
            )),
            AiItem::output_text("C2"),
        ],
    );

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 1);
    assert_eq!(request.items.len(), 3);
    assert_eq!(request.items[0].output_text_ref(), Some("C1"));
    assert!(matches!(
        request.items[1].thinking_ref(),
        Some(("authoritative R2", None))
    ));
    assert_eq!(request.items[2].output_text_ref(), Some("C2"));
}

/// Responses clients round-trip `encrypted_content` but not Stravia's private `content` text
/// (Codex drops reasoning `content`; AI SDK only replays `summary` and `encrypted_content`).
/// The projected Thinking Marker therefore rides in the opaque slot, whatever the upstream was.
async fn published_signed_thinking(
    store: &dyn HistoryMarkerStore,
    owner: &Principal,
    block: ContentBlock,
) -> HistoryMarker {
    let marker = store
        .create_thinking(
            owner,
            ThinkingMarkerInput {
                source: None,
                block,
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    marker
}

#[tokio::test]
async fn resolver_restores_protected_thinking_from_reasoning_marker_token() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    for (authoritative, preview) in [
        (
            ContentBlock::Thinking {
                thinking: "authoritative".into(),
                signature: Some("opaque-signature".into()),
            },
            true,
        ),
        (
            ContentBlock::RedactedThinking {
                data: "opaque-redacted".into(),
            },
            false,
        ),
    ] {
        let marker = published_signed_thinking(store.as_ref(), &owner, authoritative.clone()).await;
        // Stateless clients return the token alone; raw-echo clients also return the preview.
        for returned_preview in [false, preview] {
            let content = if returned_preview {
                vec![render_preview_projection_span(
                    &marker.reference,
                    0,
                    "visible preview",
                )]
            } else {
                Vec::new()
            };
            let mut request = AiRequest::new(
                "model",
                vec![AiItem::reasoning(
                    Vec::new(),
                    content,
                    Some(render_history_marker_token(&marker.reference)),
                )],
            );
            assert!(request_needs_marker_resolution(&request));
            assert_eq!(
                history_marker_references(&request.items),
                vec![marker.reference.clone()]
            );

            let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
                .await
                .unwrap();

            assert_eq!(summary.restored_thinking_segments, 1);
            assert_eq!(request.items.len(), 1, "{authoritative:?}");
            let MessageContent::Blocks(blocks) = &request.items[0].content else {
                panic!("restored Thinking is a block item");
            };
            assert_eq!(
                serde_json::to_value(blocks).unwrap(),
                serde_json::to_value([authoritative.clone()]).unwrap()
            );
        }
    }
}

#[tokio::test]
async fn resolver_never_forwards_an_unresolvable_reasoning_marker_token() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let stranger = principal("stranger");
    let marker = published_signed_thinking(
        store.as_ref(),
        &stranger,
        ContentBlock::Thinking {
            thinking: "foreign".into(),
            signature: Some("foreign-signature".into()),
        },
    )
    .await;
    for reference in [marker.reference.as_str(), "abcdefghijklmnopqrstuvwxyzab"] {
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::reasoning(
                Vec::new(),
                vec!["client note".into()],
                Some(render_history_marker_token(reference)),
            )],
        );

        let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
            .await
            .unwrap();

        assert_eq!(summary.restored_platform_segments, 0);
        assert_eq!(summary.restored_thinking_segments, 0);
        let wire = serde_json::to_string(&request.items).unwrap();
        assert!(!wire.contains(HISTORY_MARKER_PREFIX), "{wire}");
        assert!(!wire.contains("foreign"), "{wire}");
        assert!(
            request.items.iter().all(|item| item
                .reasoning_ref()
                .is_none_or(|(_, _, cipher)| cipher.is_none())),
            "{wire}"
        );
    }
}

#[test]
fn provider_ciphertext_is_never_mistaken_for_a_marker_token() {
    let native = AiItem::reasoning(
        vec!["summary".into()],
        Vec::new(),
        Some("gAAAAABprovider-ciphertext".into()),
    );
    let request = AiRequest::new("model", vec![native.clone()]);

    assert!(!request_needs_marker_resolution(&request));
    assert!(history_marker_references(&request.items).is_empty());
    assert!(
        protected_payload_digest(&ContentBlock::Reasoning {
            summary: Vec::new(),
            content: Vec::new(),
            encrypted_content: Some("gAAAAABprovider-ciphertext".into()),
        })
        .is_some()
    );
    // A Stravia token is a pointer into private history, not a provider-issued payload.
    assert!(
        protected_payload_digest(&ContentBlock::Reasoning {
            summary: Vec::new(),
            content: Vec::new(),
            encrypted_content: Some(render_history_marker_token("abcdefghijklmnopqrstuvwxyzab")),
        })
        .is_none()
    );
}

#[tokio::test]
async fn reserved_thinking_reference_is_in_memory_until_atomic_creation() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let reserved = reserve_thinking_marker();

    assert!(
        store
            .resolve(&owner, &reserved.reference)
            .await
            .unwrap()
            .is_none()
    );
    let marker = store
        .create_reserved_thinking(
            &owner,
            &reserved,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: None,
                },
                activity: reserved.activity.clone(),
            },
        )
        .await
        .unwrap();

    assert_eq!(marker.reference, reserved.reference);
    let stored = store
        .resolve(&owner, &marker.reference)
        .await
        .unwrap()
        .expect("complete reserved Thinking Marker");
    assert!(matches!(
        stored.segment,
        Some(HiddenHistorySegment::Thinking {
            block: ContentBlock::Thinking {
                thinking,
                signature: None,
            },
            ..
        }) if thinking == "authoritative"
    ));
}

#[tokio::test]
async fn resolver_keeps_content_preview_as_text_after_marker_deletion() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let reference = "abcdefghijklmnopqrstuvwxyzab";
    let edited_preview = render_preview_projection_span(reference, 0, "\n> retained client text\n");
    let mut request = AiRequest::new("model", vec![AiItem::output_text(edited_preview)]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_platform_segments, 0);
    assert_eq!(summary.restored_thinking_segments, 0);
    assert_eq!(
        request.items[0].output_text_ref(),
        Some("\n> retained client text\n")
    );
}

#[tokio::test]
async fn resolver_replaces_reasoning_previews_and_restores_redacted_blocks() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let source = ThinkingSource {
        namespace: "provider:model".into(),
        protocol: Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.into()),
        actual_model: "actual-model".into(),
        target_id: "original-target".into(),
        authority: Some("provider:deployment".into()),
        issued: Vec::new(),
    };
    let encrypted = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: Some(source.clone()),
                block: ContentBlock::Reasoning {
                    summary: vec!["authoritative summary".into()],
                    content: vec!["authoritative content".into()],
                    encrypted_content: Some("opaque-encrypted-content".into()),
                },
                activity: "Preserving encrypted reasoning".into(),
            },
        )
        .await
        .unwrap();
    let redacted = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::RedactedThinking {
                    data: "opaque-redacted-content".into(),
                },
                activity: "Preserving redacted reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(
            &owner,
            &[encrypted.reference.clone(), redacted.reference.clone()],
        )
        .await
        .unwrap();
    let preview = AiItem::reasoning(
        vec![render_preview_projection_span(
            &encrypted.reference,
            0,
            "visible summary",
        )],
        vec![render_preview_projection_span(
            &encrypted.reference,
            1,
            "visible content",
        )],
        None,
    );
    let markers = AiItem::thinking(
        format!(
            "{}{}",
            render_history_marker(&encrypted),
            render_history_marker(&redacted)
        ),
        None,
    );
    let mut request = AiRequest::new("model", vec![preview, markers]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 2);
    assert_eq!(request.items.len(), 2);
    let mut expected_source_item = request.items[0].clone();
    source.stamp_item(&mut expected_source_item);
    assert_eq!(
        ThinkingSource::from_item(&request.items[0]),
        ThinkingSource::from_item(&expected_source_item)
    );
    assert_eq!(ThinkingSource::from_item(&request.items[1]), None);
    let mut response = stravia_runtime_contract::protocol::ir::AiResponse::new("response", "model");
    response.items = request.items.clone();
    let wire = stravia_protocol_codec::codec::open_responses::formatter::ResponsesResponseFormatter
        .format_response(&response);
    assert!(!wire.to_string().contains("__stravia_thinking_source"));
    assert!(!wire.to_string().contains("original-target"));
    assert!(matches!(
        request.items[0].reasoning_ref(),
        Some((summary, content, Some("opaque-encrypted-content")))
            if summary == ["authoritative summary"] && content == ["authoritative content"]
    ));
    assert!(matches!(
        &request.items[1].content,
        MessageContent::Blocks(blocks)
            if matches!(
                blocks.as_slice(),
                [ContentBlock::RedactedThinking { data }]
                    if data == "opaque-redacted-content"
            )
    ));
}

#[tokio::test]
async fn resolver_keeps_tool_use_mirrors_with_their_fragments() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "protected reasoning".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let mirrored_call = ToolCall {
        id: "call-mirrored".into(),
        name: "sum".into(),
        arguments: r#"{"a":17,"b":25}"#.into(),
        format: Default::default(),
    };
    let unmatched_call = call("call-unmatched");
    let tool_use = ContentBlock::ToolUse {
        id: mirrored_call.id.clone(),
        name: mirrored_call.name.clone(),
        input: serde_json::json!({"a": 17, "b": 25}),
        cache_control: Some(stravia_runtime_contract::protocol::ir::CacheControl::ephemeral()),
    };
    let trailing = ContentBlock::Text {
        text: std::sync::Arc::new("after tool use".into()),
        cache_control: None,
    };
    let mut item = AiItem::thinking(render_history_marker(&marker), None);
    let MessageContent::Blocks(blocks) = &mut item.content else {
        panic!("thinking item must contain blocks");
    };
    blocks.extend([tool_use.clone(), trailing.clone()]);
    // 无对应 block 的 call 位于镜像之前，确保 fallback 不依赖列表顺序。
    item.tool_calls = Some(vec![unmatched_call.clone(), mirrored_call.clone()]);
    let mut request = AiRequest::new("model", vec![item]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 1);
    assert_eq!(request.items.len(), 4);
    assert_eq!(
        request.items[0].thinking_ref(),
        Some(("protected reasoning", Some("opaque-signature")))
    );
    assert_eq!(
        serde_json::to_value(&request.items[1].content).unwrap(),
        serde_json::to_value(MessageContent::Blocks(vec![tool_use])).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&request.items[1].tool_calls).unwrap(),
        serde_json::to_value(Some(vec![mirrored_call])).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&request.items[2].content).unwrap(),
        serde_json::to_value(MessageContent::Blocks(vec![trailing])).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&request.items[3].tool_calls).unwrap(),
        serde_json::to_value(Some(vec![unmatched_call])).unwrap()
    );
    assert_eq!(
        request
            .items
            .iter()
            .flat_map(|item| item.tool_calls.iter().flatten())
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-mirrored", "call-unmatched"]
    );

    let endpoint = stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .expect("Gemini protocol pair");
    let encoded = pair
        .encode_request(request)
        .expect("encode restored history");
    let wire_calls = encoded.body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap())
        .filter_map(|part| part.get("functionCall"))
        .collect::<Vec<_>>();
    assert_eq!(
        wire_calls
            .iter()
            .map(|call| call["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["call-mirrored", "call-unmatched"]
    );
    assert_eq!(wire_calls[0]["args"], serde_json::json!({"a": 17, "b": 25}));
}

#[tokio::test]
async fn resolver_strips_mismatched_delimiters_without_retyping_visible_bytes() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let projected = format!(
        "{prefix}{reference}:text:0:start -->edited{prefix}{reference}:text:1:end -->{}",
        render_history_marker(&marker),
        prefix = PROJECTION_DELIMITER_PREFIX,
        reference = marker.reference,
    );
    let mut request = AiRequest::new("model", vec![AiItem::thinking(projected, None)]);

    resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(request.items.len(), 2);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("edited", None))
    ));
    assert!(matches!(
        request.items[1].thinking_ref(),
        Some(("authoritative", Some("opaque-signature")))
    ));
}

#[tokio::test]
async fn resolver_treats_marker_removal_as_an_explicit_projection_edit() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let marker = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, std::slice::from_ref(&marker.reference))
        .await
        .unwrap();
    let mut request = AiRequest::new(
        "model",
        vec![AiItem::thinking(
            render_text_projection_span(&marker.reference, 0, "client edit"),
            None,
        )],
    );

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_platform_segments, 0);
    assert_eq!(summary.restored_thinking_segments, 0);
    assert_eq!(request.items.len(), 1);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("client edit", None))
    ));
}

#[tokio::test]
async fn resolver_restores_multiple_markers_at_block_boundaries_once_in_order() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let first = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "first authoritative".into(),
                    signature: Some("first-signature".into()),
                },
                activity: "Preserving first reasoning".into(),
            },
        )
        .await
        .unwrap();
    let second = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "second authoritative".into(),
                    signature: Some("second-signature".into()),
                },
                activity: "Preserving second reasoning".into(),
            },
        )
        .await
        .unwrap();
    store
        .publish(&owner, &[first.reference.clone(), second.reference.clone()])
        .await
        .unwrap();
    let projected = format!(
        "{}middle{}{}",
        render_history_marker(&first),
        render_history_marker(&second),
        render_history_marker(&first)
    );
    let mut request = AiRequest::new("model", vec![AiItem::thinking(projected, None)]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_thinking_segments, 2);
    assert_eq!(request.items.len(), 3);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("first authoritative", Some("first-signature")))
    ));
    assert!(matches!(
        request.items[1].thinking_ref(),
        Some(("middle", None))
    ));
    assert!(matches!(
        request.items[2].thinking_ref(),
        Some(("second authoritative", Some("second-signature")))
    ));
}

#[tokio::test]
async fn resolver_strips_unpublished_and_expired_markers_without_losing_visible_text() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let unpublished = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "unpublished".into(),
                    signature: Some("opaque".into()),
                },
                activity: "Unpublished reasoning".into(),
            },
        )
        .await
        .unwrap();
    let expired = store
        .create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "expired".into(),
                    signature: Some("opaque".into()),
                },
                activity: "Expired reasoning".into(),
            },
        )
        .await
        .unwrap();
    let projected = format!(
        "{}visible{}",
        render_history_marker(&unpublished),
        render_history_marker(&expired)
    );
    let mut request = AiRequest::new("model", vec![AiItem::thinking(projected, None)]);

    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .unwrap();

    assert_eq!(summary.restored_platform_segments, 0);
    assert_eq!(summary.restored_thinking_segments, 0);
    assert_eq!(request.items.len(), 1);
    assert!(matches!(
        request.items[0].thinking_ref(),
        Some(("visible", None))
    ));
}

#[test]
fn thinking_source_round_trips_unknown_guest_protocol_identity() {
    let source = ThinkingSource {
        namespace: "opaque-target".into(),
        protocol: Some(
            stravia_runtime_contract::protocol::ids::ProtocolIdentity::new(
                "acme/private-inference-v7",
            ),
        ),
        actual_model: "model".into(),
        target_id: "target".into(),
        authority: Some("opaque-deployment".into()),
        issued: Vec::new(),
    };

    let encoded = serde_json::to_value(&source).expect("serialize Thinking source");
    assert_eq!(encoded["protocol"], "acme/private-inference-v7");
    assert_eq!(
        serde_json::from_value::<ThinkingSource>(encoded).expect("deserialize Thinking source"),
        source
    );
}

#[tokio::test]
async fn resolver_leaves_private_syntax_inside_tool_output_unchanged() {
    let store = sqlite_store().await;
    let owner = principal("owner");
    let reference = "abcdefghijklmnopqrstuvwxyzab";
    let fixture = format!(
        "let marker = \"{}{}\";",
        render_text_projection_span(reference, 0, "visible"),
        render_history_marker_reference(reference)
    );
    let mut request = AiRequest::new(
        "model",
        vec![AiItem::function_call_output(
            "call-read",
            serde_json::Value::String(fixture.clone()),
        )],
    );

    assert!(
        history_marker_references(&request.items).is_empty(),
        "tool output cannot carry an active History Marker"
    );
    let summary = resolve_request_markers(store.as_ref(), &owner, &mut request)
        .await
        .expect("tool output must bypass History Marker resolution");

    assert_eq!(summary.restored_platform_segments, 0);
    assert_eq!(summary.restored_thinking_segments, 0);
    assert!(matches!(
        &request.items[0].content,
        MessageContent::Text(text) if text.as_str() == fixture
    ));
}

async fn assert_marker_retention_floor(store: Arc<dyn HistoryMarkerStore>) {
    let owner = principal("marker-retention-owner");
    let marker = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web_search".into(),
                call: call("retention-call"),
                activity: "Searching".into(),
                execution_limit: Duration::from_secs(60),
            },
        )
        .await
        .expect("create marker");
    let started_at = chrono::Utc::now().timestamp_millis();

    store
        .sweep(started_at + 1_000, Duration::from_secs(3600))
        .await
        .expect("early sweep");
    assert!(
        store
            .resolve(&owner, &marker.reference)
            .await
            .unwrap()
            .is_some(),
        "未发布标记在 pending 窗口内不得回收"
    );

    store
        .sweep(started_at + 2 * 3600 * 1_000, Duration::from_secs(3600))
        .await
        .expect("pending sweep");
    assert!(
        store
            .resolve(&owner, &marker.reference)
            .await
            .unwrap()
            .is_none()
    );

    let published = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web_search".into(),
                call: call("published-retention-call"),
                activity: "Searching".into(),
                execution_limit: Duration::from_secs(60),
            },
        )
        .await
        .expect("create published marker");
    store
        .publish(&owner, std::slice::from_ref(&published.reference))
        .await
        .expect("publish marker");
    let published_at = chrono::Utc::now().timestamp_millis();
    store
        .sweep(
            published_at + 6 * 24 * 3600 * 1_000,
            Duration::from_secs(7 * 24 * 3600),
        )
        .await
        .expect("retained sweep");
    assert!(
        store
            .resolve(&owner, &published.reference)
            .await
            .unwrap()
            .is_some(),
        "已发布标记在 N 内必须保留"
    );
    store
        .sweep(
            published_at + 8 * 24 * 3600 * 1_000,
            Duration::from_secs(7 * 24 * 3600),
        )
        .await
        .expect("expired sweep");
    assert!(
        store
            .resolve(&owner, &published.reference)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn sqlite_marker_reclaims_only_after_pending_or_published_floor() {
    assert_marker_retention_floor(sqlite_store().await).await;
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_marker_reclaims_only_after_pending_or_published_floor() -> anyhow::Result<()> {
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = Arc::new(SqlHistoryMarkerStore::postgres(pool.clone()));
    assert_marker_retention_floor(store.clone()).await;
    let owner = principal("public-owner");
    let marker = store
        .create_platform(
            &owner,
            PlatformMarkerInput {
                tool_id: "web_search".into(),
                call: call("restart"),
                activity: "Searching".into(),
                execution_limit: Duration::from_secs(120),
            },
        )
        .await?;
    let now = chrono::Utc::now().timestamp_millis();
    let id = store
        .create_public_execution(
            &owner,
            &marker.reference,
            PublicExecutionInput {
                source_run_id: None,
                retention: Duration::from_secs(60),
                deadline_unix_ms: now + 60_000,
            },
        )
        .await?;
    store
        .handoff_public_execution(&owner, &id, &|| true)
        .await?;
    sqlx::query("UPDATE public_tool_executions SET owner_replica_id='other' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO replica_leases(replica_id,role,expires_at) VALUES ('other','gateway',now()+interval '1 hour')").execute(&pool).await?;
    store.recover_public_executions().await?;
    assert_eq!(
        store
            .resolve_public_execution(&owner, &id)
            .await?
            .expect("live execution")
            .state,
        PlatformExecutionState::Pending
    );
    sqlx::query("DELETE FROM replica_leases WHERE replica_id='other'")
        .execute(&pool)
        .await?;
    store.recover_public_executions().await?;
    assert_eq!(
        store
            .resolve_public_execution(&owner, &id)
            .await?
            .expect("retained execution")
            .state,
        PlatformExecutionState::Interrupted
    );
    assert_eq!(store.sweep(now + 8 * 86_400_000, Duration::ZERO).await?, 1);
    assert!(store.resolve_public_execution(&owner, &id).await?.is_none());
    // 其他隔离测试库的写事务也会压住集群 xmin；此处验证水位通过后的回收。
    crate::content_store::postgres::wait_for_fixture_watermark(&pool).await?;
    assert!(crate::content_store::sweep_postgres(&pool).await? > 0);
    db.cleanup().await?;
    Ok(())
}

/// 不经本 Gateway 写门协调的写者（例如另一进程）短暂持有写锁，期间执行 `operation`。
async fn during_outside_write<T>(pool: &sqlx::SqlitePool, operation: impl Future<Output = T>) -> T {
    let mut connection = sqlx::sqlite::SqliteConnection::connect_with(&pool.connect_options())
        .await
        .expect("outside SQLite connection");
    let transaction = connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("outside SQLite write lock");
    let outside = async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        transaction
            .commit()
            .await
            .expect("release outside SQLite write lock");
    };
    let (result, ()) = tokio::join!(operation, outside);
    result
}

#[tokio::test]
async fn sqlite_marker_writes_wait_for_writer_outside_the_gateway() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_db::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    let store = SqlHistoryMarkerStore::sqlite(pool.clone());
    let owner = principal("owner");
    let platform = |id: &str, execution_limit| PlatformMarkerInput {
        tool_id: "web-search".into(),
        call: call(id),
        activity: "Searching the web".into(),
        execution_limit,
    };
    let expired = store
        .create_platform(&owner, platform("expired", Duration::from_millis(1)))
        .await
        .unwrap();
    let running = store
        .create_platform(&owner, platform("running", Duration::from_secs(30)))
        .await
        .unwrap();
    store
        .claim_execution(
            &owner,
            &running.reference,
            "worker",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    let thinking = during_outside_write(
        &pool,
        store.create_thinking(
            &owner,
            ThinkingMarkerInput {
                source: None,
                block: ContentBlock::Thinking {
                    thinking: "authoritative".into(),
                    signature: Some("opaque-signature".into()),
                },
                activity: "Preserving protected reasoning".into(),
            },
        ),
    )
    .await;
    let finished = during_outside_write(
        &pool,
        store.finish_execution(
            &owner,
            &running.reference,
            "worker",
            PlatformExecutionState::Completed,
            HiddenHistorySegment::Platform {
                call: call("running"),
                result: ContentBlock::ToolResult {
                    content_kind: Some(
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    ),
                    tool_use_id: "running".into(),
                    content: serde_json::json!({"answer": "stable"}),
                    is_error: Some(false),
                    cache_control: None,
                },
            },
        ),
    )
    .await;
    let expired = during_outside_write(&pool, store.resolve(&owner, &expired.reference)).await;

    assert!(
        thinking.is_ok() && finished.is_ok() && expired.is_ok(),
        "marker writes must wait for the outside writer: thinking={:?} finished={:?} expired={:?}",
        thinking.err(),
        finished.err(),
        expired.as_ref().err()
    );
    assert_eq!(
        expired.unwrap().expect("expired marker").execution_state,
        Some(PlatformExecutionState::Failed)
    );
}
