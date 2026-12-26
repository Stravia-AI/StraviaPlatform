use super::*;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::Role;

#[test]
fn watsonx_filters_unified_controls_without_official_equivalents() {
    let mut request = WatsonxTextChatV1
        .decode_request(serde_json::json!({
            "model_id": "ibm/granite", "messages": [{"role": "user", "content": "hello"}],
            "time_limit": 0, "logprobs": true, "top_logprobs": 0, "n": 0,
            "tool_choice_option": "none", "unknown": {"nested": true}
        }))
        .unwrap();
    request.parameters.store = Some(false);
    request.parameters.audio = Some(stravia_runtime_contract::protocol::ir::AudioOutput {
        voice: Some("alloy".into()),
        format: None,
    });
    request.parameters.top_k = Some(0);
    request.parameters.cache.key = Some("cache".into());
    let (body, _) = WatsonxTextChatV1.encode_request(request).unwrap();
    assert_eq!(body["logprobs"], true);
    assert_eq!(body["top_logprobs"], 0);
    assert_eq!(body["n"], 0);
    assert_eq!(body["tool_choice_option"], "none");
    for unsupported in [
        "time_limit",
        "store",
        "audio",
        "top_k",
        "prompt_cache_key",
        "stream",
        "tool_choice",
        "unknown",
    ] {
        assert!(body.get(unsupported).is_none(), "{unsupported}");
    }
}

#[test]
fn encodes_watsonx_model_id_and_uses_a_distinct_stream_route() {
    let request = AiRequest::new(
        "ibm/granite-4-h-small",
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text("hello".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );

    let (body, _) = WatsonxTextChatV1.encode_request(request).unwrap();
    assert_eq!(body["model_id"], "ibm/granite-4-h-small");
    assert!(body.get("model").is_none());
    assert_eq!(
        WatsonxTextChatV1.request_path("ibm/granite-4-h-small", false),
        "/ml/v1/text/chat"
    );
    assert_eq!(
        WatsonxTextChatV1.request_path("ibm/granite-4-h-small", true),
        "/ml/v1/text/chat_stream"
    );
}

#[test]
fn watsonx_keeps_tool_text_and_following_image_separate() {
    use stravia_protocol_contract::protocol::ir::{ContentBlock, MediaSource, ToolCall};
    let url = "https://example.invalid/image";
    let request = AiRequest::new(
        "model",
        vec![
            AiItem::function_call(ToolCall::json("c", "read", "{}")),
            AiItem {
                role: Role::Tool,
                tool_call_id: Some("c".into()),
                content: MessageContent::Blocks(vec![ContentBlock::Image {
                    source: MediaSource::Url(url.into()),
                    detail: None,
                    cache_control: None,
                }]),
                tool_calls: None,
                meta: None,
            },
        ],
    );
    let (body, _) = WatsonxTextChatV1.encode_request(request).unwrap();
    assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "c");
    assert_eq!(
        body["messages"][1],
        serde_json::json!({"role":"tool","tool_call_id":"c","content":""})
    );
    assert_eq!(body["messages"][2]["role"], "user");
    assert_eq!(body["messages"][2]["content"][0]["image_url"]["url"], url);
}

#[test]
fn watsonx_egress_wraps_plain_text_tool_calls_and_never_leaks_private_meta() {
    use stravia_protocol_contract::protocol::ir::{AiItemMetadata, ToolCall};

    let mut call_item = AiItem::function_call(ToolCall::plain_text(
        "call_wx_1",
        "exec",
        "node \"\\${p}view.cjs\"",
    ));
    let mut meta = AiItemMetadata::default();
    meta.insert_extension("__stravia_verified_history_replay", serde_json::json!(true))
        .unwrap();
    meta.insert_extension(
        "__open_responses_item_fields",
        serde_json::json!({"note": "private"}),
    )
    .unwrap();
    call_item.meta = Some(Box::new(meta));

    let request = AiRequest::new(
        "ibm/granite-4-h-small",
        vec![
            AiItem {
                role: Role::User,
                content: MessageContent::Text("run".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
            call_item,
            AiItem::function_call_output("call_wx_1", serde_json::json!("ok")),
        ],
    );
    let (body, _) = WatsonxTextChatV1.encode_request(request).unwrap();
    let serialized = serde_json::to_string(&body).unwrap();
    let args: serde_json::Value = serde_json::from_str(
        body["messages"][1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        args,
        serde_json::json!({"input": "node \"\\${p}view.cjs\""})
    );
    assert!(!serialized.contains("__stravia_"));
    assert!(!serialized.contains("__open_responses_"));
    assert!(!serialized.contains("__devin_"));
}
