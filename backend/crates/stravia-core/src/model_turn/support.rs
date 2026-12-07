use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::Role;
use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

pub(crate) fn explicit_chat_reasoning_field(resp: &AiResponse) -> Option<&serde_json::Value> {
    resp.vendor
        .ingress
        .get(CHAT_REASONING_FIELD_META)
        .filter(|value| value.is_null() || value.as_str().is_some_and(str::is_empty))
}

/// True when an item already carries readable reasoning, in which case the
/// empty Chat `reasoning_content` field must not be restored.
fn item_has_visible_reasoning(item: &AiItem) -> bool {
    item.thinking_ref()
        .is_some_and(|(text, _)| !text.is_empty())
        || item.reasoning_ref().is_some_and(|(summary, content, _)| {
            summary.iter().chain(content).any(|text| !text.is_empty())
        })
        || item
            .meta
            .as_ref()
            .and_then(|meta| meta.get("reasoning_content"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.is_empty())
}

/// History container accepted by completed-response restoration.
/// Owned items mutate in place; shared windows detach for required metadata changes.
pub(crate) trait ChatReasoningItem:
    crate::generation_chain::HistoryItem + From<AiItem>
{
    fn item_mut(&mut self) -> &mut AiItem;
}

impl ChatReasoningItem for AiItem {
    fn item_mut(&mut self) -> &mut AiItem {
        self
    }
}

pub(crate) fn restore_response_history<T: ChatReasoningItem>(
    items: &mut Vec<T>,
    output_start: usize,
    response_group: &str,
    field: Option<&serde_json::Value>,
) {
    restore_chat_reasoning_field(items, output_start, field);
    // 调用方刚追加了一个完整响应；只记录这个事实，不从条目邻接关系推断。
    for item in &mut items[output_start..] {
        stravia_runtime_contract::protocol::ir::response::mark_response_history(
            std::slice::from_mut(item.item_mut()),
            response_group,
        );
    }
}

fn restore_chat_reasoning_field<T: ChatReasoningItem>(
    items: &mut Vec<T>,
    output_start: usize,
    field: Option<&serde_json::Value>,
) {
    let Some(value) = field.filter(|value| value.is_null() || value.as_str() == Some("")) else {
        return;
    };
    if items[output_start..]
        .iter()
        .any(|item| item_has_visible_reasoning(item.history_item()))
    {
        return;
    }
    // 字段随响应的可回放项保留；最终消息形状由目标协议编码器投影。
    // 不制造 Thinking，也不能把字段附到随后会被丢弃的受保护推理项。
    let mut restored = false;
    for item in &mut items[output_start..] {
        if !chat_reasoning_target(item.history_item()) {
            continue;
        }
        if chat_reasoning_field_missing(item.history_item()) {
            insert_chat_reasoning_field(item.item_mut(), value);
        }
        restored = true;
    }
    if !restored {
        let mut item = AiItem::output_text("");
        insert_chat_reasoning_field(&mut item, value);
        items.push(T::from(item));
    }
}

fn chat_reasoning_target(item: &AiItem) -> bool {
    item.role == Role::Assistant && item.thinking_ref().is_none() && item.reasoning_ref().is_none()
}

fn chat_reasoning_field_missing(item: &AiItem) -> bool {
    item.meta
        .as_ref()
        .and_then(|meta| meta.get("reasoning_content"))
        .is_none()
}

fn insert_chat_reasoning_field(item: &mut AiItem, value: &serde_json::Value) {
    item.meta
        .get_or_insert_with(Default::default)
        .insert_graph_extension("reasoning_content", value.clone())
        .expect("reasoning_content is ordinary item metadata");
}

pub(crate) fn ai_response_to_deltas(
    resp: &AiResponse,
) -> Vec<stravia_runtime_contract::protocol::ir::AiStreamDelta> {
    use stravia_runtime_contract::protocol::ir::AiStreamDelta;
    let mut deltas = Vec::new();
    deltas.push(AiStreamDelta::MessageStart {
        id: if resp.id.is_empty() {
            stravia_runtime_contract::identifier::new_id()
        } else {
            resp.id.clone()
        },
        model: resp.model.clone(),
    });
    // 明确的空字段是消息形状，不是 Thinking；转流时仍须保留其存在性。
    if let Some(value) = explicit_chat_reasoning_field(resp) {
        deltas.push(AiStreamDelta::ResponseMetadata {
            metadata: serde_json::Value::Object(serde_json::Map::from_iter([(
                CHAT_REASONING_FIELD_META.to_owned(),
                value.clone(),
            )])),
        });
    }
    for (output_index, item) in resp.items.iter().enumerate() {
        if let Some(text) = item.output_text_ref()
            && !text.is_empty()
        {
            deltas.push(AiStreamDelta::TextDeltaWithMetadata {
                text: text.to_owned(),
                logprobs: Vec::new(),
                obfuscation: None,
                output_index: Some(output_index),
                content_index: Some(0),
            });
        } else if let Some(refusal) = item.refusal_ref()
            && !refusal.is_empty()
        {
            deltas.push(AiStreamDelta::RefusalDeltaWithIndex {
                text: refusal.to_owned(),
                output_index,
                content_index: 0,
            });
        } else if let Some((summary, content, _)) = item.reasoning_ref() {
            for (content_index, text) in summary.iter().enumerate() {
                deltas.push(AiStreamDelta::ReasoningSummaryDelta {
                    text: text.clone(),
                    obfuscation: None,
                    output_index: Some(output_index),
                    content_index: Some(content_index),
                });
            }
            for (content_index, text) in content.iter().enumerate() {
                deltas.push(AiStreamDelta::ThinkingDeltaWithMetadata {
                    text: text.clone(),
                    obfuscation: None,
                    output_index: Some(output_index),
                    content_index: Some(content_index),
                });
            }
        } else if let Some((text, signature)) = item.thinking_ref()
            && !text.is_empty()
        {
            deltas.push(AiStreamDelta::ThinkingDelta(text.to_owned()));
            if let Some(signature) = signature.filter(|value| !value.is_empty()) {
                deltas.push(AiStreamDelta::ThinkingSignature(signature.to_owned()));
            }
        } else if let Some(call) = item.function_call_ref() {
            if stravia_protocol_codec::codec::namespace_tools::is_custom_tool_item(item) {
                deltas.push(AiStreamDelta::ToolCallCustom {
                    index: output_index,
                });
            }
            if let Some(namespace) =
                stravia_protocol_codec::codec::namespace_tools::item_namespace(item)
            {
                deltas.push(AiStreamDelta::ToolCallNamespace {
                    index: output_index,
                    namespace: namespace.to_owned(),
                });
            }
            deltas.push(AiStreamDelta::ToolCallStart {
                index: output_index,
                id: call.id.to_string(),
                name: call.name.clone(),
            });
            if !call.arguments.is_empty() {
                deltas.push(AiStreamDelta::ToolCallDelta {
                    index: output_index,
                    arguments: call.arguments.clone(),
                });
            }
        } else if let Some(activity) = item.platform_tool_activity_ref() {
            if !activity.hidden {
                deltas.push(AiStreamDelta::PlatformToolActivityStart {
                    activity_id: activity.activity_id.clone(),
                    tool_name: activity.tool_name.clone(),
                    title: activity.title.clone(),
                    kind: activity.kind,
                    query: activity.query.clone(),
                    url: activity.url.clone(),
                    history_marker: activity.history_marker.clone(),
                    output_index: Some(output_index),
                });
                for step in &activity.steps {
                    deltas.push(AiStreamDelta::PlatformToolActivityProgress {
                        activity_id: activity.activity_id.clone(),
                        phase: step.phase.clone(),
                        message: step.message.clone(),
                        output_index: Some(output_index),
                    });
                }
            }
            deltas.push(AiStreamDelta::PlatformToolActivityDone {
                activity_id: activity.activity_id.clone(),
                tool_name: Some(activity.tool_name.clone()),
                title: Some(activity.title.clone()),
                kind: Some(activity.kind),
                status: activity.status,
                result: activity.result.clone(),
                elapsed_ms: activity.elapsed_ms.unwrap_or(0),
                history_marker: activity.history_marker.clone(),
                hidden: activity.hidden,
                output_index: Some(output_index),
            });
            continue;
        } else if let Some(raw) = item.unknown_ref() {
            deltas.push(AiStreamDelta::Unknown {
                raw: raw.to_string(),
            });
        }
        deltas.push(AiStreamDelta::ItemDone {
            index: output_index,
            item: item.clone(),
        });
    }

    deltas.push(AiStreamDelta::Usage(resp.usage.clone()));
    deltas.push(AiStreamDelta::Done {
        stop_reason: resp
            .stop_reason
            .clone()
            .unwrap_or_else(|| "stop".to_string()),
    });
    deltas
}
