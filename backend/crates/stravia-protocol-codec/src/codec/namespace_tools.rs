//! Cross-protocol projection for Open Responses tool namespaces.
//!
//! Open Responses allows grouping function tools under a `type: "namespace"`
//! declaration and tagging emitted `function_call` items with `"namespace"`.
//! Non-Responses upstreams (Anthropic Messages, Google Gemini, OpenAI Chat
//! Completions, Bedrock Converse, etc.) only accept flat function tool names.
//!
//! This module projects namespaced tools and historical namespaced calls into
//! deterministic, provider-portable flat names (`<= 64` bytes, starting with
//! `[A-Za-z_]`, containing only `[A-Za-z0-9_-]`) at the non-Responses outbound
//! boundary, fails closed on any collision or ambiguous `tool_choice`, and
//! restores the exact `(namespace, local_name)` pair on both buffered responses
//! and streaming deltas without relying on string splitting.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiItemAudience, AiItemProvenance, AiRequest, AiResponse, AiStreamDelta, ContentBlock,
    MessageContent, NamespaceMember, NativeTool, Role, ToolCall, ToolChoice, ToolSpec,
};

pub const OPEN_RESPONSES_ITEM_FIELDS_META: &str = "__open_responses_item_fields";
pub const NAMESPACE_WIRE_FIELD: &str = "namespace";
const MAX_FLAT_TOOL_NAME_LEN: usize = 64;
const MAX_HASHED_LOCAL_LEN: usize = 32;
const HASH_PREFIX_HEX_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NamespaceToolError {
    #[error(
        "tool namespace collision on flattened name '{flat_name}': {existing} conflicts with {incoming}"
    )]
    Collision {
        flat_name: String,
        existing: String,
        incoming: String,
    },
    #[error(
        "ambiguous tool_choice '{name}' matches multiple namespaces ({})",
        namespaces.join(", ")
    )]
    AmbiguousToolChoice {
        name: String,
        namespaces: Vec<String>,
    },
    #[error("invalid tool namespace declaration: {reason}")]
    InvalidNamespace { reason: String },
}

impl NamespaceToolError {
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::Collision { .. } => "tool_namespace_collision",
            Self::AmbiguousToolChoice { .. } => "invalid_request",
            Self::InvalidNamespace { .. } => "invalid_request",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolOrigin {
    Plain(String),
    Namespaced { namespace: String, name: String },
}

impl ToolOrigin {
    fn describe(&self) -> String {
        match self {
            Self::Plain(name) => format!("plain tool '{name}'"),
            Self::Namespaced { namespace, name } => format!("tool '{namespace}.{name}'"),
        }
    }
}

/// Extract a non-empty Open Responses `namespace` field from canonical item metadata.
pub fn item_namespace(item: &AiItem) -> Option<&str> {
    item.meta
        .as_ref()
        .and_then(|meta| meta.get(OPEN_RESPONSES_ITEM_FIELDS_META))
        .and_then(Value::as_object)
        .and_then(|fields| fields.get(NAMESPACE_WIRE_FIELD))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|ns| !ns.is_empty())
}

/// Record an Open Responses `namespace` field in canonical item metadata.
pub fn set_item_namespace(item: &mut AiItem, namespace: &str) {
    let trimmed = namespace.trim();
    if trimmed.is_empty() {
        return;
    }
    let meta = item.meta.get_or_insert_with(Default::default);
    let mut fields = meta
        .get(OPEN_RESPONSES_ITEM_FIELDS_META)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.insert(
        NAMESPACE_WIRE_FIELD.into(),
        Value::String(trimmed.to_owned()),
    );
    meta.insert_extension(OPEN_RESPONSES_ITEM_FIELDS_META, Value::Object(fields))
        .expect("item fields extension is not reserved");
}

/// Remove the `namespace` wire field from canonical item metadata on a flattened outbound item.
pub fn clear_item_namespace(item: &mut AiItem) {
    let Some(meta) = item.meta.as_mut() else {
        return;
    };
    let Some(mut fields) = meta
        .get(OPEN_RESPONSES_ITEM_FIELDS_META)
        .and_then(Value::as_object)
        .cloned()
    else {
        return;
    };
    if fields.remove(NAMESPACE_WIRE_FIELD).is_none() {
        return;
    }
    if fields.is_empty() {
        let _ = meta.remove_extension(OPEN_RESPONSES_ITEM_FIELDS_META);
    } else {
        meta.insert_extension(OPEN_RESPONSES_ITEM_FIELDS_META, Value::Object(fields))
            .expect("item fields extension is not reserved");
    }
}

/// Deterministically flatten `(namespace, name)` into a provider-portable tool name.
///
/// Guarantees:
/// - `1 <= len <= 64` bytes (ASCII only)
/// - starts with `[A-Za-z_]` (compatible with Gemini, Anthropic, OpenAI Chat, Bedrock)
/// - every byte is in `[A-Za-z0-9_-]`
/// - identical across turns and processes (preserves prompt KV-cache prefix stability)
pub fn flatten_tool_name(namespace: &str, name: &str) -> String {
    if is_portable_ident(namespace)
        && is_portable_ident(name)
        && starts_with_ident_head(namespace)
        && namespace.len() + 2 + name.len() <= MAX_FLAT_TOOL_NAME_LEN
    {
        return format!("{namespace}__{name}");
    }

    let hash12 = sha256_hex_12(namespace, name);
    let mut name_part = sanitize_ident(name);
    if name_part.is_empty() {
        name_part.push_str("tool");
    }
    if name_part.len() > MAX_HASHED_LOCAL_LEN {
        name_part.truncate(MAX_HASHED_LOCAL_LEN);
        trim_trailing_underscores(&mut name_part);
        if name_part.is_empty() {
            name_part.push_str("tool");
        }
    }

    // Total length = ns_prefix + "_" (1) + hash12 (12) + "__" (2) + name_part.
    let ns_budget = MAX_FLAT_TOOL_NAME_LEN - 1 - HASH_PREFIX_HEX_LEN - 2 - name_part.len();
    let mut ns_prefix = sanitize_ident(namespace);
    if ns_prefix.is_empty() || !starts_with_ident_head(&ns_prefix) {
        ns_prefix = if ns_prefix.is_empty() {
            "ns".to_owned()
        } else {
            format!("ns_{ns_prefix}")
        };
    }
    if ns_prefix.len() > ns_budget {
        ns_prefix.truncate(ns_budget);
        trim_trailing_underscores(&mut ns_prefix);
        if ns_prefix.is_empty() || !starts_with_ident_head(&ns_prefix) {
            ns_prefix = "ns".to_owned();
        }
    }

    format!("{ns_prefix}_{hash12}__{name_part}")
}

/// Per-leg bidirectional projection table for flattened tool namespaces.
#[derive(Debug, Clone, Default)]
pub struct NamespaceToolProjection {
    flat_to_origin: HashMap<String, (String, String)>,
}

impl NamespaceToolProjection {
    /// Borrow-only fast check before cloning an `Arc<AiRequest>`.
    pub fn needs_flattening(request: &AiRequest) -> bool {
        request
            .parameters
            .native_tools
            .iter()
            .any(|tool| matches!(tool, NativeTool::Namespace(_)))
            || request
                .items
                .iter()
                .any(|item| item_namespace(item).is_some())
    }

    /// Flatten all `NativeTool::Namespace` declarations, historical namespaced calls,
    /// and matching `tool_choice` references on `request` for a non-Responses egress leg.
    ///
    /// Returns `Ok(None)` when no flattened names are active (including empty namespaces).
    /// Fails closed on any flat-name collision or ambiguous `tool_choice`.
    pub fn flatten_request(request: &mut AiRequest) -> Result<Option<Self>, NamespaceToolError> {
        if !Self::needs_flattening(request) {
            return Ok(None);
        }

        let mut origins: HashMap<String, ToolOrigin> = HashMap::new();
        let mut flat_to_origin: HashMap<String, (String, String)> = HashMap::new();
        let mut local_to_flats: HashMap<String, Vec<(String, String)>> = HashMap::new();

        // 1. Register plain top-level function tools first.
        if let Some(tools) = &request.tools {
            for tool in tools {
                origins
                    .entry(tool.name.clone())
                    .or_insert_with(|| ToolOrigin::Plain(tool.name.clone()));
            }
        }

        // 2. Extract and flatten NativeTool::Namespace function members.
        let mut remaining_native_tools = Vec::with_capacity(request.parameters.native_tools.len());
        let mut flattened_tools: Vec<ToolSpec> = Vec::new();
        for native_tool in std::mem::take(&mut request.parameters.native_tools) {
            let NativeTool::Namespace(namespace) = native_tool else {
                remaining_native_tools.push(native_tool);
                continue;
            };
            let ns_name = namespace.name.trim().to_owned();
            if ns_name.is_empty() {
                return Err(NamespaceToolError::InvalidNamespace {
                    reason: "namespace name must be non-empty".into(),
                });
            }
            let ns_desc = namespace
                .description
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty());

            for member in namespace.tools {
                let NamespaceMember::Function(mut spec) = member else {
                    // Custom tools inside a namespace follow existing non-Responses degradation.
                    continue;
                };
                let local_name = spec.name.trim().to_owned();
                if local_name.is_empty() {
                    return Err(NamespaceToolError::InvalidNamespace {
                        reason: format!(
                            "namespace '{ns_name}' contains a function with empty name"
                        ),
                    });
                }
                let flat = flatten_tool_name(&ns_name, &local_name);
                let origin = ToolOrigin::Namespaced {
                    namespace: ns_name.clone(),
                    name: local_name.clone(),
                };
                if let Some(existing) = origins.get(&flat) {
                    if existing != &origin {
                        return Err(NamespaceToolError::Collision {
                            flat_name: flat,
                            existing: existing.describe(),
                            incoming: origin.describe(),
                        });
                    }
                    // Duplicate identical declaration in the same namespace: keep once.
                    continue;
                }
                origins.insert(flat.clone(), origin);
                flat_to_origin.insert(flat.clone(), (ns_name.clone(), local_name.clone()));
                local_to_flats
                    .entry(local_name)
                    .or_default()
                    .push((ns_name.clone(), flat.clone()));

                spec.name = flat;
                spec.description = merge_descriptions(ns_desc, spec.description.as_deref());
                flattened_tools.push(spec);
            }
        }
        request.parameters.native_tools = remaining_native_tools;

        // 3. Flatten historical namespaced tool calls and check plain calls for collisions.
        for item in &mut request.items {
            let ns_owned = item_namespace(item).map(str::to_owned);
            if let Some(ns_name) = ns_owned {
                if let Some(calls) = item.tool_calls.as_mut() {
                    for call in calls {
                        let flat = register_namespaced_history_call(
                            &ns_name,
                            &call.name,
                            &mut origins,
                            &mut flat_to_origin,
                        )?;
                        call.name = flat;
                    }
                }
                if let MessageContent::Blocks(blocks) = &mut item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { name, .. } = block {
                            let flat = register_namespaced_history_call(
                                &ns_name,
                                name,
                                &mut origins,
                                &mut flat_to_origin,
                            )?;
                            *name = flat;
                        }
                    }
                }
                clear_item_namespace(item);
            } else {
                if let Some(calls) = &item.tool_calls {
                    for call in calls {
                        check_plain_history_collision(&call.name, &origins)?;
                    }
                }
                if let MessageContent::Blocks(blocks) = &item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { name, .. } = block {
                            check_plain_history_collision(name, &origins)?;
                        }
                    }
                }
            }
        }

        // 4. Append flattened function tools to request.tools.
        if !flattened_tools.is_empty() {
            request
                .tools
                .get_or_insert_with(Vec::new)
                .extend(flattened_tools);
        }

        // 5. Rewrite tool_choice if it references a flattened tool.
        if let Some(choice) = request.tool_choice.as_mut() {
            match choice {
                ToolChoice::Named { name } => {
                    *name =
                        rewrite_tool_choice_name(name, &origins, &flat_to_origin, &local_to_flats)?;
                }
                ToolChoice::Allowed { names, .. } => {
                    for name in names {
                        *name = rewrite_tool_choice_name(
                            name,
                            &origins,
                            &flat_to_origin,
                            &local_to_flats,
                        )?;
                    }
                }
                ToolChoice::Auto
                | ToolChoice::None
                | ToolChoice::Required
                | ToolChoice::Native(_) => {}
            }
        }

        if flat_to_origin.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Self { flat_to_origin }))
        }
    }

    /// Look up `(namespace, local_name)` for a flattened tool name.
    pub fn resolve(&self, flat_name: &str) -> Option<(&str, &str)> {
        self.flat_to_origin
            .get(flat_name)
            .map(|(ns, local)| (ns.as_str(), local.as_str()))
    }

    /// Returns true if any flattened name in the table starts with `prefix` (used only for
    /// rare split-chunk streaming tool names).
    pub fn has_flat_prefix(&self, prefix: &str) -> bool {
        !prefix.is_empty()
            && self
                .flat_to_origin
                .keys()
                .any(|flat| flat.starts_with(prefix))
    }

    /// Restore all flattened tool calls inside a completed `AiResponse`.
    ///
    /// If a single assistant `AiItem` carries mixed blocks or multiple tool calls
    /// containing any restored namespaced tool, it is split into order-preserving
    /// canonical items so each `function_call` carries its own independent `namespace`.
    pub fn restore_response(&self, response: &mut AiResponse) {
        if self.flat_to_origin.is_empty() {
            return;
        }
        let original = std::mem::take(&mut response.items);
        let mut restored = Vec::with_capacity(original.len());
        for item in original {
            restored.extend(self.restore_response_item(item));
        }
        response.items = restored;
    }

    /// Restore a single `AiItem` in place (used for streaming `ItemDone` deltas).
    pub fn restore_item(&self, item: &mut AiItem) {
        if self.flat_to_origin.is_empty() {
            return;
        }
        let mut restored_namespace: Option<String> = None;
        let mut multiple_namespaces = false;

        if let Some(calls) = item.tool_calls.as_mut() {
            for call in calls {
                if let Some((ns, local)) = self.resolve(&call.name) {
                    call.name = local.to_owned();
                    record_single_namespace(&mut restored_namespace, &mut multiple_namespaces, ns);
                }
            }
        }
        if let MessageContent::Blocks(blocks) = &mut item.content {
            for block in blocks {
                if let ContentBlock::ToolUse { name, .. } = block
                    && let Some((ns, local)) = self.resolve(name)
                {
                    *name = local.to_owned();
                    record_single_namespace(&mut restored_namespace, &mut multiple_namespaces, ns);
                }
            }
        }
        if !multiple_namespaces && let Some(ns) = restored_namespace {
            set_item_namespace(item, &ns);
        }
    }

    pub fn into_stream_restorer(self) -> NamespaceStreamRestorer {
        NamespaceStreamRestorer::new(self)
    }

    fn item_has_flattened_call(&self, item: &AiItem) -> bool {
        let in_tool_calls = item
            .tool_calls
            .as_deref()
            .into_iter()
            .flatten()
            .any(|call| self.flat_to_origin.contains_key(&call.name));
        if in_tool_calls {
            return true;
        }
        match &item.content {
            MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolUse { name, .. } if self.flat_to_origin.contains_key(name)
                )
            }),
            MessageContent::Text(_) => false,
        }
    }

    fn restore_response_item(&self, mut item: AiItem) -> Vec<AiItem> {
        if !self.item_has_flattened_call(&item) {
            return vec![item];
        }

        // Fast path: standalone single function_call item.
        let has_mixed_blocks =
            matches!(&item.content, MessageContent::Blocks(blocks) if !blocks.is_empty());
        let has_text = matches!(&item.content, MessageContent::Text(text) if !text.is_empty());
        if item.role == Role::Assistant
            && !has_mixed_blocks
            && !has_text
            && item
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.len() == 1)
        {
            self.restore_item(&mut item);
            return vec![item];
        }

        // Mixed or multi-call assistant item (e.g. Anthropic [Thinking, Text, ToolUse(1), ToolUse(2)]):
        // split into individual canonical items so every call carries its own namespace cleanly.
        if item.role != Role::Assistant {
            self.restore_item(&mut item);
            return vec![item];
        }

        let status = item.status();
        let mut parts = Vec::new();
        let mut message = Vec::new();
        let mut represented_calls = HashSet::new();
        let flush_message = |parts: &mut Vec<AiItem>, message: &mut Vec<ContentBlock>| {
            if !message.is_empty() {
                let mut msg = AiItem {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(std::mem::take(message)),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                };
                msg.set_graph_metadata(
                    None,
                    status,
                    AiItemProvenance::Provider,
                    AiItemAudience::Client,
                );
                parts.push(msg);
            }
        };

        let content = std::mem::replace(
            &mut item.content,
            MessageContent::Text(String::new().into()),
        );
        match content {
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { .. } | ContentBlock::Refusal { .. } => {
                            message.push(block);
                        }
                        ContentBlock::Thinking { .. }
                        | ContentBlock::Reasoning { .. }
                        | ContentBlock::RedactedThinking { .. } => {
                            flush_message(&mut parts, &mut message);
                            let mut reasoning = AiItem {
                                role: Role::Assistant,
                                content: MessageContent::Blocks(vec![block]),
                                tool_calls: None,
                                tool_call_id: None,
                                meta: None,
                            };
                            reasoning.set_graph_metadata(
                                None,
                                status,
                                AiItemProvenance::Provider,
                                AiItemAudience::Client,
                            );
                            parts.push(reasoning);
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            flush_message(&mut parts, &mut message);
                            if represented_calls.insert(id.clone()) {
                                let (ns, local) = match self.resolve(&name) {
                                    Some((ns, local)) => (Some(ns), local.to_owned()),
                                    None => (None, name),
                                };
                                let mut fc = AiItem::function_call(ToolCall {
                                    id,
                                    name: local,
                                    arguments: input.to_string(),
                                });
                                fc.set_graph_metadata(
                                    None,
                                    status,
                                    AiItemProvenance::Provider,
                                    AiItemAudience::Client,
                                );
                                if let Some(ns) = ns {
                                    set_item_namespace(&mut fc, ns);
                                }
                                parts.push(fc);
                            }
                        }
                        other => {
                            message.push(other);
                        }
                    }
                }
            }
            MessageContent::Text(text) if !text.is_empty() => {
                message.push(ContentBlock::Text {
                    text,
                    cache_control: None,
                });
            }
            MessageContent::Text(_) => {}
        }
        flush_message(&mut parts, &mut message);

        if let Some(calls) = item.tool_calls {
            for mut call in calls {
                if represented_calls.insert(call.id.clone()) {
                    let ns = if let Some((ns, local)) = self.resolve(&call.name) {
                        call.name = local.to_owned();
                        Some(ns)
                    } else {
                        None
                    };
                    let mut fc = AiItem::function_call(call);
                    fc.set_graph_metadata(
                        None,
                        status,
                        AiItemProvenance::Provider,
                        AiItemAudience::Client,
                    );
                    if let Some(ns) = ns {
                        set_item_namespace(&mut fc, ns);
                    }
                    parts.push(fc);
                }
            }
        }

        parts
    }
}

#[derive(Debug, Clone)]
struct PendingToolStart {
    id: String,
    name: String,
}

/// Stateful per-attempt stream restorer that converts flattened tool names back
/// into `ToolCallNamespace` + local `ToolCallStart` / `ToolCallComplete` / `ItemDone`.
#[derive(Debug)]
pub struct NamespaceStreamRestorer {
    projection: NamespaceToolProjection,
    pending_starts: BTreeMap<usize, PendingToolStart>,
    emitted_namespaces: HashSet<usize>,
}

impl NamespaceStreamRestorer {
    pub fn new(projection: NamespaceToolProjection) -> Self {
        Self {
            projection,
            pending_starts: BTreeMap::new(),
            emitted_namespaces: HashSet::new(),
        }
    }

    pub fn projection(&self) -> &NamespaceToolProjection {
        &self.projection
    }

    pub fn push(&mut self, delta: AiStreamDelta) -> Vec<AiStreamDelta> {
        match delta {
            AiStreamDelta::ToolCallStart { index, id, name } => {
                let mut pending = self
                    .pending_starts
                    .remove(&index)
                    .unwrap_or(PendingToolStart {
                        id: String::new(),
                        name: String::new(),
                    });
                if pending.id.is_empty() && !id.is_empty() {
                    pending.id = id;
                }
                pending.name.push_str(&name);

                if let Some((ns, local)) = self.projection.resolve(&pending.name) {
                    let mut out = Vec::with_capacity(2);
                    if self.emitted_namespaces.insert(index) {
                        out.push(AiStreamDelta::ToolCallNamespace {
                            index,
                            namespace: ns.to_owned(),
                        });
                    }
                    out.push(AiStreamDelta::ToolCallStart {
                        index,
                        id: pending.id,
                        name: local.to_owned(),
                    });
                    return out;
                }

                if self.projection.has_flat_prefix(&pending.name) {
                    self.pending_starts.insert(index, pending);
                    return Vec::new();
                }

                vec![AiStreamDelta::ToolCallStart {
                    index,
                    id: pending.id,
                    name: pending.name,
                }]
            }
            AiStreamDelta::ToolCallDelta { index, arguments } => {
                let mut out = self.flush_index(index);
                out.push(AiStreamDelta::ToolCallDelta { index, arguments });
                out
            }
            AiStreamDelta::ToolCallComplete {
                index,
                mut tool_call,
            } => {
                let mut out = Vec::with_capacity(2);
                let _ = self.pending_starts.remove(&index);
                if let Some((ns, local)) = self.projection.resolve(&tool_call.name) {
                    tool_call.name = local.to_owned();
                    if self.emitted_namespaces.insert(index) {
                        out.push(AiStreamDelta::ToolCallNamespace {
                            index,
                            namespace: ns.to_owned(),
                        });
                    }
                }
                out.push(AiStreamDelta::ToolCallComplete { index, tool_call });
                out
            }
            AiStreamDelta::ItemDone { index, mut item } => {
                let mut out = self.flush_index(index);
                self.projection.restore_item(&mut item);
                out.push(AiStreamDelta::ItemDone { index, item });
                out
            }
            delta @ (AiStreamDelta::Done { .. }
            | AiStreamDelta::ResponseTerminal { .. }
            | AiStreamDelta::StreamError { .. }
            | AiStreamDelta::UnexpectedEof) => {
                let mut out = self.finish();
                out.push(delta);
                out
            }
            other => vec![other],
        }
    }

    pub fn finish(&mut self) -> Vec<AiStreamDelta> {
        let pending = std::mem::take(&mut self.pending_starts);
        let mut out = Vec::with_capacity(pending.len());
        for (index, start) in pending {
            out.extend(self.emit_pending(index, start));
        }
        out
    }

    fn flush_index(&mut self, index: usize) -> Vec<AiStreamDelta> {
        self.pending_starts
            .remove(&index)
            .map(|start| self.emit_pending(index, start))
            .unwrap_or_default()
    }

    fn emit_pending(&mut self, index: usize, start: PendingToolStart) -> Vec<AiStreamDelta> {
        if let Some((ns, local)) = self.projection.resolve(&start.name) {
            let mut out = Vec::with_capacity(2);
            if self.emitted_namespaces.insert(index) {
                out.push(AiStreamDelta::ToolCallNamespace {
                    index,
                    namespace: ns.to_owned(),
                });
            }
            out.push(AiStreamDelta::ToolCallStart {
                index,
                id: start.id,
                name: local.to_owned(),
            });
            out
        } else {
            vec![AiStreamDelta::ToolCallStart {
                index,
                id: start.id,
                name: start.name,
            }]
        }
    }
}

fn register_namespaced_history_call(
    ns_name: &str,
    local_name: &str,
    origins: &mut HashMap<String, ToolOrigin>,
    flat_to_origin: &mut HashMap<String, (String, String)>,
) -> Result<String, NamespaceToolError> {
    let flat = flatten_tool_name(ns_name, local_name);
    let origin = ToolOrigin::Namespaced {
        namespace: ns_name.to_owned(),
        name: local_name.to_owned(),
    };
    if let Some(existing) = origins.get(&flat)
        && existing != &origin
    {
        return Err(NamespaceToolError::Collision {
            flat_name: flat,
            existing: existing.describe(),
            incoming: origin.describe(),
        });
    }
    origins.insert(flat.clone(), origin);
    flat_to_origin.insert(flat.clone(), (ns_name.to_owned(), local_name.to_owned()));
    Ok(flat)
}

fn check_plain_history_collision(
    call_name: &str,
    origins: &HashMap<String, ToolOrigin>,
) -> Result<(), NamespaceToolError> {
    if let Some(existing @ ToolOrigin::Namespaced { .. }) = origins.get(call_name) {
        return Err(NamespaceToolError::Collision {
            flat_name: call_name.to_owned(),
            existing: existing.describe(),
            incoming: ToolOrigin::Plain(call_name.to_owned()).describe(),
        });
    }
    Ok(())
}

fn rewrite_tool_choice_name(
    name: &str,
    origins: &HashMap<String, ToolOrigin>,
    flat_to_origin: &HashMap<String, (String, String)>,
    local_to_flats: &HashMap<String, Vec<(String, String)>>,
) -> Result<String, NamespaceToolError> {
    if matches!(origins.get(name), Some(ToolOrigin::Plain(_))) {
        return Ok(name.to_owned());
    }
    if flat_to_origin.contains_key(name) {
        return Ok(name.to_owned());
    }
    if let Some(matches) = local_to_flats.get(name) {
        return match matches.as_slice() {
            [(_, flat)] => Ok(flat.clone()),
            many => Err(NamespaceToolError::AmbiguousToolChoice {
                name: name.to_owned(),
                namespaces: many.iter().map(|(ns, _)| ns.clone()).collect(),
            }),
        };
    }
    Ok(name.to_owned())
}

fn merge_descriptions(ns_desc: Option<&str>, tool_desc: Option<&str>) -> Option<String> {
    let tool_desc = tool_desc.map(str::trim).filter(|d| !d.is_empty());
    match (ns_desc, tool_desc) {
        (Some(ns), Some(tool)) => Some(format!("{ns}\n\n{tool}")),
        (Some(ns), None) => Some(ns.to_owned()),
        (None, Some(tool)) => Some(tool.to_owned()),
        (None, None) => None,
    }
}

fn record_single_namespace(slot: &mut Option<String>, multiple: &mut bool, ns: &str) {
    match slot {
        None => *slot = Some(ns.to_owned()),
        Some(existing) if existing == ns => {}
        Some(_) => *multiple = true,
    }
}

fn is_portable_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn starts_with_ident_head(s: &str) -> bool {
    s.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
}

fn sanitize_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            out.push(b as char);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    trim_trailing_underscores(&mut out);
    while out.starts_with('_') && out.len() > 1 {
        out.remove(0);
    }
    out
}

fn trim_trailing_underscores(s: &mut String) {
    while s.ends_with('_') && s.len() > 1 {
        s.pop();
    }
}

/// First 12 lowercase hex characters of SHA-256(namespace || 0x00 || name),
/// implemented in pure Rust (FIPS 180-4) to avoid extra codec runtime dependencies.
fn sha256_hex_12(namespace: &str, name: &str) -> String {
    let mut input = Vec::with_capacity(namespace.len() + 1 + name.len());
    input.extend_from_slice(namespace.as_bytes());
    input.push(0);
    input.extend_from_slice(name.as_bytes());
    let digest = sha256(&input);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(HASH_PREFIX_HEX_LEN);
    for &byte in &digest[..HASH_PREFIX_HEX_LEN / 2] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Inspect raw Open Responses `item_fields` map for a non-empty `namespace`.
pub(crate) fn map_namespace(fields: &Map<String, Value>) -> Option<&str> {
    fields
        .get(NAMESPACE_WIRE_FIELD)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|ns| !ns.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use stravia_runtime_contract::protocol::ir::ToolNamespace;

    #[test]
    fn pure_rust_sha256_matches_sha2_crate() {
        for (ns, name) in [
            ("multi_agent_v1", "spawn_agent"),
            (
                "mcp__very_long_namespace_name",
                "a_very_long_tool_name_exceeding_limit",
            ),
            ("", ""),
            ("ns.with.dots", "tool/with/slashes"),
        ] {
            let expected = {
                let mut hasher = Sha256::new();
                hasher.update(ns.as_bytes());
                hasher.update([0u8]);
                hasher.update(name.as_bytes());
                let bytes = hasher.finalize();
                format!(
                    "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
                )
            };
            assert_eq!(sha256_hex_12(ns, name), expected);
        }
    }

    #[test]
    fn flatten_tool_name_uses_readable_and_hashed_bounded_forms() {
        assert_eq!(
            flatten_tool_name("multi_agent_v1", "spawn_agent"),
            "multi_agent_v1__spawn_agent"
        );
        assert_eq!(
            flatten_tool_name("mcp__github", "search_issues"),
            "mcp__github__search_issues"
        );

        // Long names (>64 chars) fall back to deterministic <=64 hashed form.
        let long_ns = "mcp__enterprise_internal_analytics_platform_v2";
        let long_name = "query_quarterly_aggregated_metrics_by_region_and_segment";
        let flat = flatten_tool_name(long_ns, long_name);
        assert!(flat.len() <= 64, "len {} > 64: {flat}", flat.len());
        assert!(starts_with_ident_head(&flat), "invalid head: {flat}");
        assert!(is_portable_ident(&flat), "non-portable chars: {flat}");
        assert_eq!(flat, flatten_tool_name(long_ns, long_name));

        // Leading digit or non-portable chars get safe Gemini/Anthropic-compatible prefix.
        let dotted = flatten_tool_name("123.agent/ns", "do:thing");
        assert!(dotted.len() <= 64);
        assert!(starts_with_ident_head(&dotted), "invalid head: {dotted}");
        assert!(is_portable_ident(&dotted), "non-portable chars: {dotted}");
    }

    #[test]
    fn flatten_request_rejects_collisions_and_restores_without_string_splitting() {
        // Collision between plain tool and flattened namespace tool fails closed.
        let mut colliding = AiRequest::new("claude-sonnet-4-5", vec![]);
        colliding.tools = Some(vec![ToolSpec {
            name: "multi_agent_v1__spawn_agent".into(),
            description: None,
            parameters: json!({"type": "object"}),
            strict: None,
            defer_loading: None,
        }]);
        colliding
            .parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "multi_agent_v1".into(),
                description: None,
                tools: vec![NamespaceMember::Function(ToolSpec {
                    name: "spawn_agent".into(),
                    description: None,
                    parameters: json!({"type": "object"}),
                    strict: None,
                    defer_loading: None,
                })],
            }));
        let err = NamespaceToolProjection::flatten_request(&mut colliding)
            .expect_err("collision must fail closed");
        assert_eq!(err.error_code(), "tool_namespace_collision");

        // Double-underscore ambiguity: ("mcp__a", "b__c") vs ("mcp__a__b", "c") collide and fail closed.
        let mut dup_sep = AiRequest::new("claude-sonnet-4-5", vec![]);
        dup_sep
            .parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "mcp__a".into(),
                description: None,
                tools: vec![NamespaceMember::Function(ToolSpec {
                    name: "b__c".into(),
                    description: None,
                    parameters: json!({"type": "object"}),
                    strict: None,
                    defer_loading: None,
                })],
            }));
        dup_sep
            .parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "mcp__a__b".into(),
                description: None,
                tools: vec![NamespaceMember::Function(ToolSpec {
                    name: "c".into(),
                    description: None,
                    parameters: json!({"type": "object"}),
                    strict: None,
                    defer_loading: None,
                })],
            }));
        let err = NamespaceToolProjection::flatten_request(&mut dup_sep)
            .expect_err("ambiguous double-underscore namespaces must fail closed");
        assert_eq!(err.error_code(), "tool_namespace_collision");
    }

    #[test]
    fn flatten_and_restore_multi_namespace_mixed_response_and_stream() {
        let mut req = AiRequest::new("claude-sonnet-4-5", vec![]);
        req.parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "multi_agent_v1".into(),
                description: Some("Subagent orchestration".into()),
                tools: vec![NamespaceMember::Function(ToolSpec {
                    name: "spawn_agent".into(),
                    description: Some("Spawn a worker".into()),
                    parameters: json!({"type": "object"}),
                    strict: Some(true),
                    defer_loading: None,
                })],
            }));
        req.parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "mcp__github".into(),
                description: None,
                tools: vec![NamespaceMember::Function(ToolSpec {
                    name: "search".into(),
                    description: Some("Search repo".into()),
                    parameters: json!({"type": "object"}),
                    strict: None,
                    defer_loading: None,
                })],
            }));
        req.tool_choice = Some(ToolChoice::Named {
            name: "spawn_agent".into(),
        });

        let proj = NamespaceToolProjection::flatten_request(&mut req)
            .expect("flatten succeeds")
            .expect("projection present");

        assert!(req.parameters.native_tools.is_empty());
        let tools = req.tools.as_ref().expect("tools populated");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "multi_agent_v1__spawn_agent");
        assert_eq!(
            tools[0].description.as_deref(),
            Some("Subagent orchestration\n\nSpawn a worker")
        );
        assert_eq!(tools[1].name, "mcp__github__search");
        assert!(matches!(
            req.tool_choice,
            Some(ToolChoice::Named { ref name }) if name == "multi_agent_v1__spawn_agent"
        ));

        // Buffered response with 2 parallel ToolUse blocks from DIFFERENT namespaces in one AiItem.
        let mut resp = AiResponse::new("resp_1", "claude-sonnet-4-5");
        resp.items.push(AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "Spawning".to_owned().into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "multi_agent_v1__spawn_agent".into(),
                    input: json!({"message": "hi"}),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_2".into(),
                    name: "mcp__github__search".into(),
                    input: json!({"q": "codex"}),
                    cache_control: None,
                },
            ]),
            tool_calls: Some(vec![
                ToolCall {
                    id: "call_1".into(),
                    name: "multi_agent_v1__spawn_agent".into(),
                    arguments: "{\"message\":\"hi\"}".into(),
                },
                ToolCall {
                    id: "call_2".into(),
                    name: "mcp__github__search".into(),
                    arguments: "{\"q\":\"codex\"}".into(),
                },
            ]),
            tool_call_id: None,
            meta: None,
        });

        proj.restore_response(&mut resp);
        assert_eq!(resp.items.len(), 3);
        assert_eq!(
            resp.items[1].function_call_ref().unwrap().name,
            "spawn_agent"
        );
        assert_eq!(item_namespace(&resp.items[1]), Some("multi_agent_v1"));
        assert_eq!(resp.items[2].function_call_ref().unwrap().name, "search");
        assert_eq!(item_namespace(&resp.items[2]), Some("mcp__github"));

        // Stream restoration including split-chunk tool name.
        let mut restorer = proj.into_stream_restorer();
        let d1 = restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_s1".into(),
            name: "multi_agent_v1__".into(),
        });
        assert!(d1.is_empty(), "partial prefix waits for completion");
        let d2 = restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: String::new(),
            name: "spawn_agent".into(),
        });
        assert_eq!(d2.len(), 2);
        assert!(matches!(
            &d2[0],
            AiStreamDelta::ToolCallNamespace { index: 0, namespace } if namespace == "multi_agent_v1"
        ));
        assert!(matches!(
            &d2[1],
            AiStreamDelta::ToolCallStart { index: 0, id, name }
                if id == "call_s1" && name == "spawn_agent"
        ));
    }
}
