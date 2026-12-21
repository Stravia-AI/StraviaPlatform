//! Symmetric encoding and multi-Harness inbound replay tests for unified
//! `PlatformToolActivity` across all 4 protocol codecs.

use serde_json::{Value, json};
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiResponse, AiStreamDelta, ContentBlock, PlatformToolActivity,
    PlatformToolActivityKind, PlatformToolActivityResult, PlatformToolActivitySearchSource,
    PlatformToolActivityStatus, PlatformToolActivityStep,
    STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX, encode_signature_marker,
    format_history_marker_badge,
};

use crate::codec::anthropic::messages::{
    stream::{AnthropicResponseFormatter, AnthropicStreamFormatter},
    types::{AnthropicContent, AnthropicContentBlock, AnthropicRequest},
};
use crate::codec::google::gemini::stream::{GoogleResponseFormatter, GoogleStreamFormatter};
use crate::codec::open_responses::{
    decoder::decode_input_item as decode_open_responses_input_item,
    formatter::ResponsesResponseFormatter, stream::ResponsesStreamFormatter,
};
use crate::codec::openai::compatible::stream::{OpenAIResponseFormatter, OpenAIStreamFormatter};

const REF: &str = "abcdefghijklmnopqrstuvwxyzab";
const MARKER: &str = "<!--sh:abcdefghijklmnopqrstuvwxyzab-->";

fn sample_search_activity(hidden: bool) -> PlatformToolActivity {
    PlatformToolActivity {
        activity_id: REF.to_owned(),
        tool_name: "WebSearch".to_owned(),
        title: "搜索 Rust 1.88 发布说明".to_owned(),
        kind: PlatformToolActivityKind::WebSearch,
        query: Some("rust 1.88 release notes".to_owned()),
        url: None,
        status: PlatformToolActivityStatus::Completed,
        steps: vec![PlatformToolActivityStep {
            phase: "searching".to_owned(),
            message: Some("rust 1.88 release notes".to_owned()),
        }],
        result: Some(PlatformToolActivityResult::WebSearch {
            query: "rust 1.88 release notes".to_owned(),
            sources: vec![PlatformToolActivitySearchSource {
                url: "https://blog.rust-lang.org/2025/06/26/Rust-1.88.0.html".to_owned(),
                title: Some("Announcing Rust 1.88.0".to_owned()),
                page_age: None,
            }],
            error_code: None,
        }),
        elapsed_ms: Some(420),
        history_marker: Some(MARKER.to_owned()),
        hidden,
    }
}

fn sample_generic_activity(hidden: bool) -> PlatformToolActivity {
    PlatformToolActivity {
        activity_id: REF.to_owned(),
        tool_name: "StraviaGenerate".to_owned(),
        title: "生成猫头鹰插画".to_owned(),
        kind: PlatformToolActivityKind::MediaGeneration,
        query: None,
        url: None,
        status: PlatformToolActivityStatus::Completed,
        steps: vec![PlatformToolActivityStep {
            phase: "generating".to_owned(),
            message: Some("1024x1024".to_owned()),
        }],
        result: Some(PlatformToolActivityResult::Summary {
            summary: "generated 1 image".to_owned(),
        }),
        elapsed_ms: Some(1200),
        history_marker: Some(MARKER.to_owned()),
        hidden,
    }
}

// ── 1. Open Responses + DeepSeek Harness / Codex / OpenCode / Console Chat ──

#[test]
fn open_responses_streams_activity_and_round_trips_deepseek_harness_replay() {
    let mut formatter = ResponsesStreamFormatter::new();
    let deltas = vec![
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: REF.to_owned(),
            tool_name: "WebSearch".to_owned(),
            title: "搜索 Rust 1.88 发布说明".to_owned(),
            kind: PlatformToolActivityKind::WebSearch,
            query: Some("rust 1.88 release notes".to_owned()),
            url: None,
            history_marker: Some(MARKER.to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityProgress {
            activity_id: REF.to_owned(),
            phase: "searching".to_owned(),
            message: Some("rust 1.88 release notes".to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: REF.to_owned(),
            tool_name: Some("WebSearch".to_owned()),
            title: Some("搜索 Rust 1.88 发布说明".to_owned()),
            kind: Some(PlatformToolActivityKind::WebSearch),
            status: PlatformToolActivityStatus::Completed,
            result: sample_search_activity(false).result,
            elapsed_ms: 420,
            history_marker: Some(MARKER.to_owned()),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::TextDelta("Rust 1.88 已发布。".to_owned()),
        AiStreamDelta::Done {
            stop_reason: "stop".to_owned(),
        },
    ];
    let events = formatter.format_deltas(&deltas);

    let parsed: Vec<Value> = events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .collect();

    let added = parsed
        .iter()
        .find(|ev| ev["type"] == "response.output_item.added" && ev["item"]["type"] == "reasoning")
        .expect("reasoning added event");
    assert!(
        added["item"]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("rs_")),
        "expected canonical rs_* reasoning item id, got {:?}",
        added["item"]["id"]
    );
    assert_eq!(
        added["item"]["stravia_activity"]["title"],
        "搜索 Rust 1.88 发布说明"
    );
    assert_eq!(added["item"]["stravia_activity"]["status"], "running");

    let summary_deltas: String = parsed
        .iter()
        .filter(|ev| ev["type"] == "response.reasoning_summary_text.delta")
        .filter_map(|ev| ev["delta"].as_str())
        .collect();
    assert!(summary_deltas.contains("[Stravia · WebSearch] 搜索 Rust 1.88 发布说明"));
    assert!(summary_deltas.contains("↻ rust 1.88 release notes"));
    assert!(summary_deltas.contains("✓ 搜索 Rust 1.88 发布说明"));

    let done_item = parsed
        .iter()
        .find(|ev| ev["type"] == "response.output_item.done" && ev["item"]["type"] == "reasoning")
        .expect("reasoning done event")["item"]
        .clone();
    assert_eq!(done_item["encrypted_content"], MARKER);
    assert_eq!(done_item["stravia_activity"]["status"], "completed");
    assert_eq!(done_item["stravia_activity"]["elapsed_ms"], 420);

    // DeepSeek Harness multi-turn replay: client echoes previous output reasoning item back verbatim.
    let reasoning_item = decode_open_responses_input_item(&done_item)
        .expect("decode DSH replay item")
        .expect("decoded reasoning item");
    let blocks = match &reasoning_item.content {
        stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) => blocks,
        other => panic!("expected blocks, got {other:?}"),
    };
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::Reasoning {
            encrypted_content: Some(tok),
            ..
        } if tok == MARKER
    )));
    // `stravia_activity` MUST NOT leak into provider-bound `__open_responses_item_fields`.
    let meta_json = serde_json::to_value(&reasoning_item.meta).expect("serialize meta");
    assert!(
        meta_json
            .pointer("/__open_responses_item_fields/stravia_activity")
            .is_none(),
        "stravia_activity must never leak upstream: {meta_json}"
    );
}

#[test]
fn open_responses_hidden_mode_emits_marker_only_without_visible_text_or_card_metadata() {
    let mut response = AiResponse::new("resp_hidden", "gpt-5");
    response.items = vec![
        AiItem::platform_tool_activity(sample_search_activity(true)),
        AiItem::output_text("Done."),
    ];
    let wire = ResponsesResponseFormatter.format_response(&response);
    let output = wire["output"].as_array().expect("output array");
    let reasoning = output
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("hidden marker reasoning item");
    assert_eq!(reasoning["encrypted_content"], MARKER);
    assert_eq!(reasoning["summary"].as_array().unwrap().len(), 0);
    assert!(reasoning.get("stravia_activity").is_none());
}

// ── 2. Anthropic Messages + Claude Code & ZCode fixtures ────────────────────

#[test]
fn anthropic_claude_code_uses_server_tool_use_never_mcp_tool_use_and_bypasses_raw_passthrough() {
    let mut formatter = AnthropicStreamFormatter::new();
    let deltas = vec![
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: REF.to_owned(),
            tool_name: "WebSearch".to_owned(),
            title: "搜索 Rust 1.88 发布说明".to_owned(),
            kind: PlatformToolActivityKind::WebSearch,
            query: Some("rust 1.88 release notes".to_owned()),
            url: None,
            history_marker: Some(MARKER.to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: REF.to_owned(),
            tool_name: Some("WebSearch".to_owned()),
            title: Some("搜索 Rust 1.88 发布说明".to_owned()),
            kind: Some(PlatformToolActivityKind::WebSearch),
            status: PlatformToolActivityStatus::Completed,
            result: sample_search_activity(false).result,
            elapsed_ms: 420,
            history_marker: Some(MARKER.to_owned()),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::TextDelta("Answer.".to_owned()),
        AiStreamDelta::Done {
            stop_reason: "end_turn".to_owned(),
        },
    ];
    let events = formatter.format_deltas(&deltas);

    let wire_text: String = events.iter().map(|e| e.data.as_str()).collect();
    assert!(
        !wire_text.contains("mcp_tool_use"),
        "Claude Code crashes on mcp_tool_use"
    );
    assert!(wire_text.contains("\"type\":\"server_tool_use\""));
    assert!(wire_text.contains("\"type\":\"web_search_tool_result\""));
    assert!(wire_text.contains(&format!(
        "{STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX}{REF}"
    )));

    // Non-streaming response & inbound raw-passthrough check.
    let mut response = AiResponse::new("msg_cc_nonstream", "claude-sonnet-4-5");
    response.items = vec![
        AiItem::platform_tool_activity(sample_search_activity(false)),
        AiItem::output_text("Answer."),
    ];
    let formatted = AnthropicResponseFormatter.format_response(&response);
    let content = formatted["content"].as_array().expect("content blocks");
    let replay_req: AnthropicRequest = serde_json::from_value(json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": content },
            { "role": "user", "content": "next" }
        ]
    }))
    .expect("deserialize replay");
    let assistant_blocks = match &replay_req.messages[1].content {
        AnthropicContent::Blocks(blocks) => blocks,
        _ => panic!("expected blocks"),
    };
    assert!(
        assistant_blocks
            .iter()
            .any(AnthropicContentBlock::is_stravia_synthetic_server_block),
        "synthetic server blocks must bypass raw passthrough"
    );
}

#[test]
fn anthropic_zcode_generic_tool_emits_signed_thinking_and_hidden_emits_signature_only() {
    let mut response = AiResponse::new("msg_zcode", "claude-sonnet-4-5");
    response.items = vec![
        AiItem::platform_tool_activity(sample_generic_activity(false)),
        AiItem::output_text("Image ready."),
    ];
    let visible = AnthropicResponseFormatter.format_response(&response);
    let blocks = visible["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "thinking");
    assert!(
        blocks[0]["thinking"]
            .as_str()
            .unwrap()
            .contains("[Stravia · StraviaGenerate] 生成猫头鹰插画")
    );
    assert_eq!(blocks[0]["signature"], encode_signature_marker(REF));

    let block: AnthropicContentBlock = serde_json::from_value(blocks[0].clone()).unwrap();
    assert!(block.is_stravia_synthetic_server_block());

    let mut hidden_response = AiResponse::new("msg_zcode_hidden", "claude-sonnet-4-5");
    hidden_response.items = vec![
        AiItem::platform_tool_activity(sample_generic_activity(true)),
        AiItem::output_text("Image ready."),
    ];
    let hidden = AnthropicResponseFormatter.format_response(&hidden_response);
    let hidden_blocks = hidden["content"].as_array().unwrap();
    assert_eq!(hidden_blocks[0]["type"], "thinking");
    assert_eq!(hidden_blocks[0]["thinking"], "");
    assert_eq!(hidden_blocks[0]["signature"], encode_signature_marker(REF));
}

// ── 3. OpenAI Chat Completions + Antigravity fixture ────────────────────────

#[test]
fn openai_compatible_streams_reasoning_content_for_antigravity_and_respects_hidden() {
    let mut formatter = OpenAIStreamFormatter::new();
    let deltas = vec![
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: REF.to_owned(),
            tool_name: "WebSearch".to_owned(),
            title: "搜索 Rust 1.88 发布说明".to_owned(),
            kind: PlatformToolActivityKind::WebSearch,
            query: None,
            url: None,
            history_marker: Some(MARKER.to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityProgress {
            activity_id: REF.to_owned(),
            phase: "searching".to_owned(),
            message: Some("fetching".to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: REF.to_owned(),
            tool_name: Some("WebSearch".to_owned()),
            title: Some("搜索 Rust 1.88 发布说明".to_owned()),
            kind: Some(PlatformToolActivityKind::WebSearch),
            status: PlatformToolActivityStatus::Completed,
            result: sample_search_activity(false).result,
            elapsed_ms: 420,
            history_marker: Some(MARKER.to_owned()),
            hidden: false,
            output_index: None,
        },
    ];
    let events = formatter.format_deltas(&deltas);

    let reasoning_text: String = events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert!(reasoning_text.contains("[Stravia · WebSearch] 搜索 Rust 1.88 发布说明"));
    assert!(reasoning_text.contains("↻ fetching"));
    assert!(reasoning_text.contains("✓ 搜索 Rust 1.88 发布说明"));

    // Hidden mode omits visible `[Stravia · ...]` lines in non-streaming response
    // while retaining the hidden History Marker so multi-turn replay stays lossless.
    let mut hidden_response = AiResponse::new("chatcmpl_hidden", "gpt-5");
    hidden_response.items = vec![
        AiItem::platform_tool_activity(sample_search_activity(true)),
        AiItem::output_text("Done."),
    ];
    let formatted = OpenAIResponseFormatter.format_response(&hidden_response);
    let hidden_reasoning = formatted["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .expect("hidden OpenAI response must still carry history_marker");
    assert!(!hidden_reasoning.contains("[Stravia · WebSearch]"));
    assert!(hidden_reasoning.contains(&format_history_marker_badge(REF)));
}

// ── 4. Google Gemini fixture ────────────────────────────────────────────────

#[test]
fn google_gemini_emits_thought_parts_and_thought_signature_in_visible_and_hidden_modes() {
    use crate::codec::google::gemini::{decoder::GoogleDecoder, stream::client_history_output};

    let assert_history = |projected: Vec<AiItem>, streaming, parts: &[Value]| {
        let replay = GoogleDecoder
            .decode_with_model(
                json!({"contents": [{"role": "model", "parts": parts}]}),
                "gemini-2.5-pro",
                streaming,
            )
            .unwrap();
        assert_eq!(json!(replay.items), json!(projected));
    };
    let mut formatter = GoogleStreamFormatter::new();
    formatter.capture_history();
    let deltas = vec![
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: REF.to_owned(),
            tool_name: "WebSearch".to_owned(),
            title: "搜索 Rust 1.88 发布说明".to_owned(),
            kind: PlatformToolActivityKind::WebSearch,
            query: None,
            url: None,
            history_marker: Some(MARKER.to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityProgress {
            activity_id: REF.to_owned(),
            phase: "searching".to_owned(),
            message: Some("rust 1.88 release notes".to_owned()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: REF.to_owned(),
            tool_name: Some("WebSearch".to_owned()),
            title: Some("搜索 Rust 1.88 发布说明".to_owned()),
            kind: Some(PlatformToolActivityKind::WebSearch),
            status: PlatformToolActivityStatus::Completed,
            result: sample_search_activity(false).result,
            elapsed_ms: 420,
            history_marker: Some(MARKER.to_owned()),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::TextDelta("Done.".into()),
    ];
    let events = formatter.format_deltas(&deltas);

    let parsed: Vec<Value> = events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .collect();
    let expected_sig = encode_signature_marker(REF);
    assert!(parsed.iter().any(|ev| {
        ev["candidates"][0]["content"]["parts"][0]["thought"] == true
            && ev["candidates"][0]["content"]["parts"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("[Stravia · WebSearch]"))
    }));
    assert!(parsed.iter().any(|ev| {
        ev["candidates"][0]["content"]["parts"][0]["thoughtSignature"] == expected_sig
    }));

    let mut untimed = sample_search_activity(false);
    untimed.elapsed_ms = None;
    let mut response = AiResponse::new("untimed", "gemini-2.5-pro");
    response.items = vec![AiItem::platform_tool_activity(untimed)];
    let untimed_wire = GoogleResponseFormatter.format_response(&response);
    let untimed_parts = untimed_wire["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert!(!untimed_parts[0]["text"].as_str().unwrap().contains("0ms"));
    assert_history(client_history_output(&response), false, untimed_parts);

    // Visible mode non-streaming: thought part carries visible activity text + thoughtSignature.
    let mut visible_response = AiResponse::new("gem_visible", "gemini-2.5-pro");
    visible_response.items = vec![
        AiItem::platform_tool_activity(sample_search_activity(false)),
        AiItem::output_text("Done."),
    ];
    let visible_formatted = GoogleResponseFormatter.format_response(&visible_response);
    let visible_parts = visible_formatted["candidates"][0]["content"]["parts"]
        .as_array()
        .expect("visible parts");
    assert_eq!(visible_parts[0]["thought"], true);
    assert!(
        visible_parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("[Stravia · WebSearch]")
    );
    assert_eq!(visible_parts[0]["thoughtSignature"], expected_sig);
    assert_history(
        client_history_output(&visible_response),
        false,
        visible_parts,
    );
    let streamed_parts: Vec<_> = parsed
        .iter()
        .flat_map(|event| {
            event["candidates"][0]["content"]["parts"]
                .as_array()
                .unwrap()
                .iter()
                .cloned()
        })
        .collect();
    assert_history(formatter.take_history().unwrap(), true, &streamed_parts);

    // Hidden mode non-streaming: zero visible activity text, signature paired onto output part.
    let mut hidden_response = AiResponse::new("gem_hidden", "gemini-2.5-pro");
    hidden_response.items = vec![
        AiItem::platform_tool_activity(sample_search_activity(true)),
        AiItem::output_text("Done."),
    ];
    let formatted = GoogleResponseFormatter.format_response(&hidden_response);
    let parts = formatted["candidates"][0]["content"]["parts"]
        .as_array()
        .expect("parts");
    assert!(parts.iter().any(|p| p["thoughtSignature"] == expected_sig));
    assert_history(client_history_output(&hidden_response), false, parts);
    assert!(parts.iter().all(|p| {
        !p["text"]
            .as_str()
            .unwrap_or_default()
            .contains("[Stravia · ")
    }));
}

#[test]
fn anthropic_parallel_generic_tools_isolate_thinking_blocks_and_signatures() {
    let ref_a = "aaaa1111bbbb2222cccc3333dddd";
    let ref_b = "eeee4444ffff5555gggg6666hhhh";
    let mut formatter = AnthropicStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: ref_a.into(),
            tool_name: "StraviaGenerate".into(),
            title: "Generating portrait".into(),
            kind: PlatformToolActivityKind::MediaGeneration,
            query: None,
            url: None,
            history_marker: Some(format!("<!--sh:{ref_a}-->")),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: ref_b.into(),
            tool_name: "AgentCall".into(),
            title: "Summarizing notes".into(),
            kind: PlatformToolActivityKind::Generic,
            query: None,
            url: None,
            history_marker: Some(format!("<!--sh:{ref_b}-->")),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityProgress {
            activity_id: ref_a.into(),
            phase: "rendering".into(),
            message: Some("50%".into()),
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: ref_a.into(),
            tool_name: Some("StraviaGenerate".into()),
            title: Some("Generating portrait".into()),
            kind: Some(PlatformToolActivityKind::MediaGeneration),
            status: PlatformToolActivityStatus::Completed,
            result: Some(PlatformToolActivityResult::Summary {
                summary: "1 image".into(),
            }),
            elapsed_ms: 900,
            history_marker: Some(format!("<!--sh:{ref_a}-->")),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: ref_b.into(),
            tool_name: Some("AgentCall".into()),
            title: Some("Summarizing notes".into()),
            kind: Some(PlatformToolActivityKind::Generic),
            status: PlatformToolActivityStatus::Completed,
            result: None,
            elapsed_ms: 1200,
            history_marker: Some(format!("<!--sh:{ref_b}-->")),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let parsed: Vec<Value> = events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .collect();
    let signatures: Vec<(u64, String)> = parsed
        .iter()
        .filter(|ev| {
            ev["type"] == "content_block_delta" && ev["delta"]["type"] == "signature_delta"
        })
        .map(|ev| {
            (
                ev["index"].as_u64().unwrap(),
                ev["delta"]["signature"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(signatures.len(), 2);
    assert_eq!(signatures[0].1, encode_signature_marker(ref_a));
    assert_eq!(signatures[1].1, encode_signature_marker(ref_b));
    assert_ne!(
        signatures[0].0, signatures[1].0,
        "parallel tool signatures must land on distinct thinking blocks"
    );
}

#[test]
fn openai_stream_emits_activity_history_marker_and_separates_from_preceding_thinking() {
    let reference = "openaiactmarkertest00000001";
    let mut formatter = OpenAIStreamFormatter::new();
    let events = formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "chatcmpl_1".into(),
            model: "m".into(),
        },
        AiStreamDelta::ThinkingDelta(
            "<!--sp:start:thinkingref0000000000000001:0:raw-->Private thought.<!--sp:end:thinkingref0000000000000001:0:raw-->".into(),
        ),
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: reference.into(),
            tool_name: "StraviaRead".into(),
            title: "Read history".into(),
            kind: PlatformToolActivityKind::Generic,
            query: None,
            url: None,
            history_marker: None,
            output_index: None,
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: reference.into(),
            tool_name: Some("StraviaRead".into()),
            title: Some("Read history".into()),
            kind: Some(PlatformToolActivityKind::Generic),
            status: PlatformToolActivityStatus::Completed,
            result: None,
            elapsed_ms: 42,
            history_marker: Some(format!("<!--sh:{reference}-->")),
            hidden: false,
            output_index: None,
        },
        AiStreamDelta::TextDelta("Final answer".into()),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);

    let reasoning: String = events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert!(
        reasoning.contains("<!--sp:end:thinkingref0000000000000001:0:raw-->\n[Stravia · StraviaRead] Read history\n"),
        "activity start must begin on its own line after preceding thinking: {reasoning:?}"
    );
    assert!(
        reasoning.contains(&format!("{}\n", format_history_marker_badge(reference))),
        "OpenAI stream must emit PlatformToolActivity history_marker: {reasoning:?}"
    );

    // Off mode (hidden: true) must omit visible lines but still emit the marker.
    let mut hidden_formatter = OpenAIStreamFormatter::new();
    let hidden_events = hidden_formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "chatcmpl_2".into(),
            model: "m".into(),
        },
        AiStreamDelta::PlatformToolActivityDone {
            activity_id: reference.into(),
            tool_name: Some("StraviaRead".into()),
            title: Some("Read history".into()),
            kind: Some(PlatformToolActivityKind::Generic),
            status: PlatformToolActivityStatus::Completed,
            result: None,
            elapsed_ms: 15,
            history_marker: Some(format!("<!--sh:{reference}-->")),
            hidden: true,
            output_index: None,
        },
        AiStreamDelta::TextDelta("Hidden answer".into()),
        AiStreamDelta::Done {
            stop_reason: "stop".into(),
        },
    ]);
    let hidden_reasoning: String = hidden_events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert!(!hidden_reasoning.contains("[Stravia · StraviaRead]"));
    assert!(
        hidden_reasoning.contains(&format_history_marker_badge(reference)),
        "hidden OpenAI activity must still emit history_marker: {hidden_reasoning:?}"
    );

    // Start delta carrying history_marker must flush it immediately (for mid-execution disconnect recovery)
    // and Done carrying the same marker must not duplicate it.
    let mut start_marker_formatter = OpenAIStreamFormatter::new();
    let start_events = start_marker_formatter.format_deltas(&[
        AiStreamDelta::MessageStart {
            id: "chatcmpl_3".into(),
            model: "m".into(),
        },
        AiStreamDelta::PlatformToolActivityStart {
            activity_id: reference.into(),
            tool_name: "StraviaGenerate".into(),
            title: "Generating image".into(),
            kind: PlatformToolActivityKind::Generic,
            query: None,
            url: None,
            history_marker: Some(format!("<!--sh:{reference}-->")),
            output_index: None,
        },
    ]);
    let start_reasoning: String = start_events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        start_reasoning
            .matches(&format_history_marker_badge(reference))
            .count(),
        1,
        "start delta must publish history_marker immediately: {start_reasoning:?}"
    );
    let done_events =
        start_marker_formatter.format_deltas(&[AiStreamDelta::PlatformToolActivityDone {
            activity_id: reference.into(),
            tool_name: Some("StraviaGenerate".into()),
            title: Some("Generating image".into()),
            kind: Some(PlatformToolActivityKind::Generic),
            status: PlatformToolActivityStatus::Completed,
            result: None,
            elapsed_ms: 80,
            history_marker: Some(format!("<!--sh:{reference}-->")),
            hidden: false,
            output_index: None,
        }]);
    let done_reasoning: String = done_events
        .iter()
        .filter_map(|ev| serde_json::from_str::<Value>(&ev.data).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["reasoning_content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        done_reasoning
            .matches(&format_history_marker_badge(reference))
            .count(),
        0,
        "done delta must not duplicate history_marker already published on start: {done_reasoning:?}"
    );
}

#[test]
fn anthropic_decoder_excludes_synthetic_activity_thinking_from_reasoning_meta() {
    let raw = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 128,
        "messages": [
            {"role": "user", "content": "hi"},
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "[Stravia · StraviaRead] 翻阅历史对话"},
                    {
                        "type": "thinking",
                        "thinking": "[Stravia · StraviaRead] ✓ 翻阅历史对话 (96ms)",
                        "signature": "stravia_sh:abc123def456ghi789jkl012mno"
                    },
                    {"type": "text", "text": "OK"}
                ]
            },
            {"role": "user", "content": "next"}
        ]
    });
    let req = crate::codec::anthropic::messages::decoder::AnthropicDecoder
        .decode_request(raw)
        .unwrap();
    let assistant = req
        .items
        .iter()
        .find(|item| item.role == stravia_runtime_contract::protocol::ir::Role::Assistant)
        .expect("assistant item");
    assert!(
        assistant
            .meta
            .as_ref()
            .and_then(|meta| meta.get("reasoning_content"))
            .is_none(),
        "synthetic Stravia thinking blocks must not populate meta.reasoning_content: {:?}",
        assistant.meta
    );
}

#[test]
fn gemini_hidden_stravia_signature_preserves_thought_carrier_and_coalesces_stream_parts() {
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiResponse, ContentBlock, MessageContent, encode_signature_marker,
    };

    let sig = encode_signature_marker("abcdefghijklmnopqrstuvwxyzab");

    // Non-streaming: standalone empty-thought Stravia signature before text must stay
    // on its own `thought: true` part (never hoisted onto the following non-thought text part).
    let mut response = AiResponse::new("resp-1", "gemini-2.5-pro");
    response.items = vec![
        AiItem::thinking("", Some(sig.clone())),
        AiItem::output_text("Final answer."),
    ];
    let formatted =
        crate::codec::google::gemini::stream::GoogleResponseFormatter.format_response(&response);
    let parts = formatted["candidates"][0]["content"]["parts"]
        .as_array()
        .expect("parts");
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(parts[0]["thought"], serde_json::json!(true));
    assert_eq!(parts[0]["thoughtSignature"], serde_json::json!(sig));
    assert_eq!(parts[1]["text"], serde_json::json!("Final answer."));
    assert!(parts[1].get("thoughtSignature").is_none());

    // Streaming replay: client echoing separate `{text, thought:true}` + `{text:"", thought:true, thoughtSignature:"stravia:h:..."}`
    // coalesces back into a single signed Thinking block without duplicating the preview.
    let replay = serde_json::json!({
        "contents": [
            {"role": "user", "parts": [{"text": "hi"}]},
            {
                "role": "model",
                "parts": [
                    {"text": "public thought", "thought": true},
                    {"text": "", "thought": true, "thoughtSignature": sig},
                    {"text": "Final answer."}
                ]
            }
        ]
    });
    let decoded = crate::codec::google::gemini::decoder::GoogleDecoder
        .decode_request(replay)
        .unwrap();
    let model = decoded
        .items
        .iter()
        .find(|item| item.role == stravia_runtime_contract::protocol::ir::Role::Assistant)
        .expect("assistant item");
    let MessageContent::Blocks(blocks) = &model.content else {
        panic!("expected blocks");
    };
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(matches!(
        &blocks[0],
        ContentBlock::Thinking { thinking, signature: Some(s) }
            if thinking == "public thought" && s == &sig
    ));
    assert!(matches!(
        &blocks[1],
        ContentBlock::Text { text, .. } if text.as_ref() == "Final answer."
    ));
}
