//! 客户端 ID 携带 Principal 隔离的历史引用和调用随机量。引用只供投影，不能据此认领等待者。
use super::*;
use crate::{generation_chain::GenerationChainWrite, history_marker};
use stravia_runtime_contract::protocol::ir::vendor_ext::IngressCarrier;
use stravia_runtime_contract::protocol::ir::{AiItem, ContentBlock, MessageContent, Role};

pub(super) fn wire_id(reference: &str) -> String {
    format!("ct_{reference}_{:016x}", rand::random::<u64>())
}

pub(crate) fn is_candidate(id: &str) -> bool {
    reference(id).is_some()
}

fn reference(id: &str) -> Option<&str> {
    let (parent, nonce) = id.strip_prefix("ct_")?.split_once('_')?;
    (history_marker::valid_reference(parent)
        && nonce.len() == 16
        && nonce.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(parent)
}

#[derive(PartialEq, Debug)]
pub(crate) struct Receipt {
    pub(super) value: Value,
    pub(super) kind: Option<ToolResultContentKind>,
    pub(super) is_error: bool,
}
pub(crate) type Receipts = HashMap<String, Receipt>;

fn invalid() -> PlatformToolError {
    PlatformToolError::new("Invalid, expired or mismatched child tool receipts")
}

fn results(items: &[AiItem], owned: impl Fn(&str) -> bool) -> Result<Receipts, PlatformToolError> {
    let mut receipts = HashMap::new();
    let mut accept = |id: &str, receipt: Receipt| {
        if let Some(old) = receipts.get(id) {
            if old != &receipt {
                return Err(invalid());
            }
        } else {
            receipts.insert(id.to_owned(), receipt);
        }
        Ok(())
    };
    for item in items {
        let top = item.tool_call_id.as_deref().filter(|id| owned(id));
        match &item.content {
            MessageContent::Text(text) => {
                if let Some(id) = top {
                    accept(
                        id,
                        Receipt {
                            value: Value::String((**text).clone()),
                            kind: Some(ToolResultContentKind::Json),
                            is_error: false,
                        },
                    )?;
                }
            }
            MessageContent::Blocks(blocks) => {
                let mut matched = false;
                for block in blocks {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        content_kind,
                        is_error,
                        ..
                    } = block
                        && owned(tool_use_id)
                    {
                        if top.is_some_and(|id| id != tool_use_id.as_str()) {
                            return Err(invalid());
                        }
                        matched = true;
                        accept(
                            tool_use_id,
                            Receipt {
                                value: content.clone(),
                                kind: *content_kind,
                                is_error: is_error.unwrap_or(false),
                            },
                        )?;
                    }
                }
                if let Some(top_id) = top
                    && !matched
                {
                    let value = serde_json::to_value(blocks).map_err(|_| invalid())?;
                    accept(
                        top_id,
                        Receipt {
                            value,
                            kind: Some(ToolResultContentKind::ContentBlocks),
                            is_error: false,
                        },
                    )?;
                }
            }
        }
    }
    Ok(receipts)
}

fn visit(item: &AiItem, mut f: impl FnMut(&str)) {
    for call in item.tool_calls.iter().flatten() {
        f(&call.id);
    }
    if let Some(id) = item.tool_call_id.as_deref() {
        f(id);
    }
    if let MessageContent::Blocks(blocks) = &item.content {
        for block in blocks {
            if let ContentBlock::ToolUse { id, .. }
            | ContentBlock::ToolResult {
                tool_use_id: id, ..
            } = block
            {
                f(id);
            }
        }
    }
}

pub(crate) fn carrier(reference: &str) -> AiItem {
    AiItem {
        role: Role::Assistant,
        content: MessageContent::Text(
            history_marker::render_history_marker_token(reference).into(),
        ),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

fn strip(item: &mut AiItem, owned: impl Fn(&str) -> bool) -> bool {
    if item.tool_call_id.as_deref().is_some_and(&owned) {
        return false;
    }
    let mut changed = false;
    if let Some(calls) = &mut item.tool_calls {
        calls.retain(|call| {
            let child = owned(&call.id);
            changed |= child;
            !child
        });
        if calls.is_empty() {
            item.tool_calls = None;
        }
    }
    let empty = match &mut item.content {
        MessageContent::Blocks(blocks) => {
            blocks.retain(|block| {
                let child = matches!(block,ContentBlock::ToolUse{id,..} | ContentBlock::ToolResult{tool_use_id:id,..} if owned(id));
                changed |= child;
                !child
            });
            blocks.is_empty()
        }
        MessageContent::Text(text) => text.is_empty(),
    };
    !changed || !empty || item.tool_calls.is_some()
}

#[derive(Default)]
pub(crate) struct Projection {
    pub(crate) gaps: Vec<usize>,
    pub(crate) receipts: Option<(String, Receipts)>,
}

/// 在任何模型目标、重试和压缩前清除子交换，保留其余项与原始 gap 的对应关系。
pub(crate) async fn project(
    gateway: &Gateway,
    principal: &Principal,
    write: Option<&GenerationChainWrite>,
    request: &mut Arc<AiRequest>,
) -> Result<Projection, PlatformToolError> {
    let parent = write.and_then(GenerationChainWrite::parent_id);
    let active = parent.is_some_and(|id| super::session::waiting(principal, id));
    let mut candidates = HashSet::new();
    let mut declared = HashSet::new();
    for item in &request.items {
        visit(item, |id| {
            if reference(id).is_some() {
                candidates.insert(id.to_owned());
            }
        });
        if item.role == Role::Assistant {
            for call in item.tool_calls.iter().flatten() {
                declared.insert(call.id.as_str());
            }
        }
    }
    if candidates.is_empty() && !active {
        return Ok(Projection::default());
    }
    let candidates = candidates.into_iter().collect::<Vec<_>>();
    let bindings = super::bindings::resolve(gateway, principal, &candidates)
        .await
        .map_err(|_| invalid())?;
    if candidates
        .iter()
        .any(|id| !bindings.contains_key(id) && !declared.contains(id.as_str()))
    {
        return Err(invalid());
    }
    let mut projection = Projection::default();
    let delta = write.map_or(request.items.as_slice(), |write| {
        write.request_delta().items.as_slice()
    });
    let mut waiting = bindings
        .values()
        .filter(|binding| {
            !binding.published && super::session::waiting(principal, &binding.generation)
        })
        .map(|binding| binding.generation.as_str());
    let delivery = if active { parent } else { waiting.next() };
    if waiting.any(|id| Some(id) != delivery) {
        return Err(invalid());
    }
    let active = delivery.is_some();
    if let Some(delivery) = delivery {
        let verified = write
            .ok_or_else(invalid)?
            .verified_child_delta(delivery)
            .await
            .ok_or_else(invalid)?;
        let current = |id: &str| {
            bindings
                .get(id)
                .is_some_and(|binding| binding.generation == delivery)
        };
        let receipts = results(verified, current)?;
        if receipts.is_empty() {
            return Err(invalid());
        }
        projection.receipts = Some((delivery.to_owned(), receipts));
    } else if bindings.is_empty() {
        return Ok(projection);
    }
    let mut published = HashSet::new();
    for binding in bindings.values() {
        if binding.published {
            published.insert(binding.reference.as_str());
        } else if !active {
            return Err(interrupted());
        }
    }
    if !active {
        let tail = delta
            .iter()
            .rposition(|item| {
                matches!(item.role, Role::Assistant | Role::User) && item.tool_call_id.is_none()
            })
            .map_or(0, |pos| pos + 1);
        if !results(&delta[tail..], |id| bindings.contains_key(id))?.is_empty() {
            return Err(invalid());
        }
    }
    let request = Arc::make_mut(request);
    let old = std::mem::take(&mut request.items);
    projection.gaps.reserve(old.len() + 1);
    projection.gaps.push(0);
    for mut item in old {
        visit(&item, |id| {
            if let Some(binding) = bindings.get(id)
                && published.remove(binding.reference.as_str())
            {
                request.items.push(carrier(&binding.reference));
            }
        });
        if strip(&mut item, |id| bindings.contains_key(id)) {
            request.items.push(item);
        }
        projection.gaps.push(request.items.len());
    }
    IngressCarrier::AnthropicMessages.take(&mut request.meta.vendor.ingress);
    crate::router::clear_previous_response_id(request);
    Ok(projection)
}
