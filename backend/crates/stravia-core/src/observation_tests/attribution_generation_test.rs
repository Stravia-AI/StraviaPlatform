use std::sync::Arc;
use stravia_observation::history_tail::Window;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiRequest, AiResponse, MessageContent, Role, ToolCall,
};

use crate::generation_chain::{GenerationChain, GenerationSource};

fn user(text: &str) -> AiItem {
    AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new(text.into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

fn tool_call(id: &str) -> AiItem {
    AiItem::function_call(ToolCall {
        id: id.into(),
        name: "lookup".into(),
        arguments: serde_json::json!({"q": id}).to_string(),
        format: Default::default(),
    })
}

fn tool_result(id: &str) -> AiItem {
    AiItem::function_call_output(id, serde_json::json!({"ok": id}))
}

#[tokio::test]
async fn received_prefix_reconstructs_real_generation_input_without_output_or_graph_metadata() {
    let backend = Arc::new(crate::turn_chain::test_store().await);
    let chain = GenerationChain::from_turn_chain(
        backend.clone(),
        None,
        crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let principal = Principal::new("owner");
    let request = |items| {
        let mut request = AiRequest::new("model", items);
        request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        request
    };
    let source = GenerationSource::Hook {
        protocol: OPEN_RESPONSES_2026_04_24,
    };
    let mut root = chain
        .begin(principal.clone(), request(vec![user("task")]))
        .await
        .unwrap();
    let mut output = AiResponse::new("root-response", "model");
    output.items = vec![tool_call("call-1")];
    root.stage(&mut output, &source, None);
    root.persist().await.unwrap();

    let incoming = vec![user("task"), tool_call("call-1"), tool_result("call-1")];
    let mut receipt = chain
        .begin(principal.clone(), request(incoming.clone()))
        .await
        .unwrap();
    let mut thinking = AiResponse::new("thinking-response", "model");
    thinking.items = vec![AiItem::thinking("not replayed", None)];
    receipt.stage(&mut thinking, &source, None);
    receipt.persist().await.unwrap();
    let receipt_id = receipt.id().to_owned();
    drop(receipt);
    drop(root);
    drop(chain);

    let restarted = GenerationChain::from_turn_chain(
        backend,
        None,
        crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let mut replay = incoming.clone();
    replay.push(user("reminder"));
    let current = Window::capture_received_input(&replay).unwrap();
    let mut visited_receipt = false;
    assert!(
        restarted
            .visit_ancestor_client_items(
                &principal,
                &receipt_id,
                &mut None,
                |node, items, input_end| {
                    if node != receipt_id {
                        return;
                    }
                    visited_receipt = true;
                    assert_eq!(input_end, incoming.len());
                    assert!(items.len() > input_end);
                    assert_ne!(
                        serde_json::to_value(&items[..input_end]).unwrap(),
                        serde_json::to_value(&incoming).unwrap(),
                        "stored ancestor call carries server graph IDs/provenance"
                    );
                    let reconstructed =
                        Window::capture_received_input(&items[..input_end]).unwrap();
                    assert!(reconstructed.is_received_prefix_with_only_new_users(&current));
                    let mut different_result = replay.clone();
                    different_result[2] =
                        AiItem::function_call_output("call-1", serde_json::json!("changed"));
                    assert!(!reconstructed.is_received_prefix_with_only_new_users(
                        &Window::capture_received_input(&different_result).unwrap()
                    ));
                    let mut different_instruction = replay.clone();
                    let mut instruction = user("new instructions");
                    instruction.role = Role::System;
                    different_instruction.insert(0, instruction);
                    assert!(!reconstructed.is_received_prefix_with_only_new_users(
                        &Window::capture_received_input(&different_instruction).unwrap()
                    ));
                }
            )
            .await
            .unwrap()
    );
    assert!(visited_receipt);
}
