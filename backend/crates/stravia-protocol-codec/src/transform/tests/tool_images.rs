use super::*;
use stravia_runtime_contract::protocol::ir::ToolResultContentKind;

const URL: &str = "https://example.invalid/tool.png";
const INLINE: &str = "data:image/png;base64,aGk=";

#[test]
fn responses_tool_images_follow_the_entire_parallel_batch() {
    let pair = ProtocolTransform::global()
        .bind(
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let outputs = [
        json!([{"type":"input_image","image_url":INLINE}]),
        json!([{"type":"input_image","image_url":URL,"detail":"original"}]),
        json!([{"type":"input_text","text":"caption"},{"type":"input_image","image_url":INLINE}]),
        json!([{"type":"input_file","file_data":"aGk="}]),
        json!([{"type":"input_audio","audio_url":"data:audio/wav;base64,aGk="}]),
    ];
    let mut input: Vec<_> = (0..outputs.len()).map(|i| json!({"type":"function_call","call_id":format!("c{i}"),"name":"read","arguments":"{}"})).collect();
    input.extend(outputs.into_iter().enumerate().map(|(i,output)| json!({"type":"function_call_output","call_id":format!("c{i}"),"output":output})));
    input.push(json!({"role":"user","content":"continue"}));
    let request = pair
        .decode_request(json!({"model":"model","input":input}))
        .unwrap();
    let body = pair.encode_request(request).unwrap().body;
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 6, "{messages:?}");
    assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 3);
    for (i, text) in ["", "", "caption"].into_iter().enumerate() {
        assert_eq!(messages[0]["tool_calls"][i]["id"], format!("c{i}"));
        assert_eq!(
            messages[i + 1],
            json!({"role":"tool","tool_call_id":format!("c{i}"),"content":text})
        );
    }
    assert_eq!(
        messages[4],
        json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":INLINE}},
            {"type":"image_url","image_url":{"url":URL,"detail":"high"}},
            {"type":"image_url","image_url":{"url":INLINE}}
        ]})
    );
    assert_eq!(messages[5], json!({"role":"user","content":"continue"}));
}

#[test]
fn responses_tool_images_do_not_turn_provider_file_ids_into_urls() {
    let pair = ProtocolTransform::global()
        .bind(
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let input = |image: Value| {
        json!({"model":"model","input":[
            {"type":"function_call","call_id":"c","name":"read","arguments":"{}"},
            {"type":"function_call_output","call_id":"c","output":[image]}
        ]})
    };
    // 定版 Responses 入口要求 image_url；历史 IR 仍可带供应商文件引用。
    assert!(
        pair.decode_request(input(json!({"type":"input_image","file_id":"file_image"})))
            .is_err()
    );
    let mut request = pair
        .decode_request(input(json!({"type":"input_image","image_url":URL})))
        .unwrap();
    request.items.last_mut().unwrap().content = MessageContent::Blocks(vec![ContentBlock::Image {
        source: MediaSource::FileId {
            file_id: "file_image".into(),
            detail: None,
        },
        detail: None,
        cache_control: None,
    }]);
    let body = pair.encode_request(request).unwrap().body;
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("tool_calls").is_none() && m["role"] != "tool")
    );
    assert!(!body.to_string().contains("file_image"));
}

#[test]
fn chat_tool_images_survive_roundtrip() {
    let chat = OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1;
    let pair = ProtocolTransform::global().bind(chat, chat).unwrap();
    let image = json!({"type":"image_url","image_url":{"url":URL,"detail":"low"}});
    let request = pair.decode_request(json!({"model":"model","messages":[
        {"role":"assistant","tool_calls":[{"type":"function","id":"c","function":{"name":"read","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c","content":[image]}
    ]})).unwrap();
    let body = pair.encode_request(request).unwrap().body;
    assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "c");
    assert_eq!(
        body["messages"][1],
        json!({"role":"tool","tool_call_id":"c","content":""})
    );
    assert_eq!(
        body["messages"][2],
        json!({"role":"user","content":[image]})
    );
}

#[test]
fn nested_cache_breakpoints_roundtrip_through_typed_blocks() {
    let pair = ProtocolTransform::global()
        .bind(ANTHROPIC_MESSAGES_2023_06_01, ANTHROPIC_MESSAGES_2023_06_01)
        .unwrap();
    let cache = json!({"type":"ephemeral","ttl":"1h"});
    let parts = json!([
        {"type":"text","text":"ok","cache_control":cache},
        {"type":"image","source":{"type":"url","url":URL},"cache_control":cache},
        {"type":"document","source":{"type":"blocks","content":[]},"cache_control":cache},
        {"type":"search_result","source":"src","title":"hit","content":[],"cache_control":cache}
    ]);
    let request = pair
        .decode_request(json!({"model":"model","max_tokens":100,"messages":[
            {"role":"user","content":"inspect"},
            {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":parts}]}
        ]}))
        .unwrap();
    assert!(
        !request
            .meta
            .vendor
            .ingress
            .contains_key("__anthropic_raw_messages")
    );
    let MessageContent::Blocks(blocks) = &request.items.last().unwrap().content else {
        panic!()
    };
    let ContentBlock::ToolResult { content, .. } = &blocks[0] else {
        panic!()
    };
    let typed: Vec<ContentBlock> = serde_json::from_value(content.clone()).unwrap();
    assert_eq!(typed.len(), 4);
    let replay = pair.encode_request(request).unwrap().body;
    assert_eq!(replay["messages"][2]["content"][0]["content"], parts);
}

#[test]
fn parallel_anthropic_results_keep_surviving_calls_and_reasoning() {
    let pair = ProtocolTransform::global()
        .bind(
            ANTHROPIC_MESSAGES_2023_06_01,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let request=pair.decode_request(json!({"model":"model","max_tokens":100,"messages":[
        {"role":"user","content":"inspect"},
        {"role":"assistant","content":[
            {"type":"thinking","thinking":"plan","signature":"opaque"},
            {"type":"text","text":"running"},
            {"type":"tool_use","id":"a","name":"read","input":{}},
            {"type":"tool_use","id":"b","name":"read","input":{}},
            {"type":"tool_use","id":"c","name":"read","input":{}}
        ]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"a","is_error":true,"content":[{"type":"image","source":{"type":"url","url":URL}}]},
            {"type":"tool_result","tool_use_id":"b","content":[{"type":"image","source":{"type":"file_id","file_id":"file_image"}}]},
            {"type":"tool_result","tool_use_id":"c","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGk="}}]}
        ]}
    ]})).unwrap();
    let body = pair.encode_request(request).unwrap().body;
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[1]["content"], "running");
    assert_eq!(messages[1]["reasoning_content"], "plan");
    assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 2);
    for (i, id) in ["a", "c"].into_iter().enumerate() {
        assert_eq!(messages[1]["tool_calls"][i]["id"], id);
        assert_eq!(
            messages[2 + i],
            json!({"role":"tool","tool_call_id":id,"content":""})
        );
    }
    assert_eq!(
        messages[4],
        json!({"role":"user","content":[{"type":"image_url","image_url":{"url":URL}},{"type":"image_url","image_url":{"url":INLINE}}]})
    );
}

#[test]
fn grouped_tool_results_never_reassign_another_calls_content() {
    let pair = ProtocolTransform::global()
        .bind(
            ANTHROPIC_MESSAGES_2023_06_01,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let result = |id: &str, content: Value| ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content,
        content_kind: Some(ToolResultContentKind::ContentBlocks),
        is_error: None,
        cache_control: None,
    };
    let encode = |blocks| {
        let mut item = AiItem::function_call_output("a", json!(""));
        item.content = MessageContent::Blocks(blocks);
        let request = AiRequest::new(
            "model",
            vec![
                AiItem::function_call(ToolCall::json("b", "read", "{}")),
                item,
            ],
        );
        pair.encode_request(request).unwrap().body
    };
    let body = encode(vec![
        result("a", json!([])),
        result(
            "",
            json!([{"type":"image","source":{"type":"url","url":URL}}]),
        ),
    ]);
    assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "b");
    assert_eq!(body["messages"][1]["tool_call_id"], "b");
    let body = encode(vec![
        ContentBlock::Text {
            text: "prefix".to_owned().into(),
            cache_control: None,
        },
        result("b", json!("second")),
    ]);
    assert_eq!(
        body["messages"][1],
        json!({"role":"tool","tool_call_id":"a","content":"prefix"})
    );
    assert_eq!(
        body["messages"][2],
        json!({"role":"tool","tool_call_id":"b","content":"second"})
    );
}

#[test]
fn anthropic_tool_images_obey_content_kind_and_call_boundaries() {
    let pair = ProtocolTransform::global()
        .bind(
            ANTHROPIC_MESSAGES_2023_06_01,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap();
    let image = json!({"type":"image","source":{"type":"url","url":URL},"detail":"original","cache_control":{"type":"ephemeral"}});
    let unknown = json!({"type":"unknown","raw":{"private":"discard"}});
    for (content, expected, images) in [
        (json!([image]), Some(""), 1),
        (json!([image, unknown]), Some(""), 1),
        (
            json!([{"type":"text","text":"a"},image,image,{"type":"text","text":"b"}]),
            Some("ab"),
            2,
        ),
        (json!([unknown]), None, 0),
        (json!([]), None, 0),
        (
            json!([{"type":"image","source":{"type":"file_id","file_id":"file_image"}}]),
            None,
            0,
        ),
        (
            json!([{"type":"document","source":{"type":"plain_text","data":"discard"}}]),
            None,
            0,
        ),
        (
            json!([{"type":"video","source":{"type":"url","url":URL}}]),
            None,
            0,
        ),
    ] {
        let request = pair.decode_request(json!({"model":"model","max_tokens":100,"messages":[
            {"role":"user","content":"read"},
            {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":content,"cache_control":{"type":"ephemeral"}}]}
        ]})).unwrap();
        let body = pair.encode_request(request).unwrap().body;
        let messages = body["messages"].as_array().unwrap();
        assert!(!body.to_string().contains("discard"));
        if let Some(text) = expected {
            assert_eq!(messages[1]["tool_calls"][0]["id"], "c");
            assert_eq!(
                messages[2],
                json!({"role":"tool","tool_call_id":"c","content":text})
            );
            let part = json!({"type":"image_url","image_url":{"url":URL,"detail":"high"}});
            assert_eq!(
                messages[3],
                json!({"role":"user","content":vec![part;images]})
            );
        } else {
            assert!(
                messages
                    .iter()
                    .all(|m| m.get("tool_calls").is_none() && m["role"] != "tool")
            );
        }
    }

    let image = json!({"type":"image","source":{"type":"url","url":URL}});
    let result = |id: &str, kind| ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: json!([image]),
        content_kind: Some(kind),
        is_error: None,
        cache_control: None,
    };
    let request = AiRequest::new(
        "model",
        vec![AiItem {
            role: Role::Tool,
            content: MessageContent::Blocks(vec![
                ContentBlock::ToolResult {
                    tool_use_id: "unsupported".into(),
                    content: json!([]),
                    content_kind: Some(ToolResultContentKind::ContentBlocks),
                    is_error: None,
                    cache_control: None,
                },
                result("json", ToolResultContentKind::Json),
                result("native", ToolResultContentKind::ContentBlocks),
            ]),
            tool_calls: None,
            tool_call_id: Some("unsupported".into()),
            meta: None,
        }],
    );
    let body = pair.encode_request(request).unwrap().body;
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["tool_calls"][0]["id"], "json");
    assert_eq!(messages[0]["tool_calls"][1]["id"], "native");
    assert_eq!(
        messages[1],
        json!({"role":"tool","tool_call_id":"json","content":json!([image]).to_string()})
    );
    assert_eq!(
        messages[2],
        json!({"role":"tool","tool_call_id":"native","content":""})
    );
    assert_eq!(messages[3]["content"].as_array().unwrap().len(), 1);
}
