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
    CustomTool, MessageContent, NamespaceMember, NativeTool, Role, ToolArgumentsFormat, ToolCall,
    ToolChoice, ToolSpec,
};

pub use stravia_runtime_contract::protocol::ir::OPEN_RESPONSES_ITEM_FIELDS_META;
pub const NAMESPACE_WIRE_FIELD: &str = "namespace";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CUSTOM_TOOL_FREEFORM_HINT: &str =
    "This tool takes freeform text. Put the complete raw text in the \"input\" string argument.";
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
    PlainCustom(String),
    Namespaced { namespace: String, name: String },
    NamespacedCustom { namespace: String, name: String },
}

impl ToolOrigin {
    fn describe(&self) -> String {
        match self {
            Self::Plain(name) => format!("plain tool '{name}'"),
            Self::PlainCustom(name) => format!("custom tool '{name}'"),
            Self::Namespaced { namespace, name } => format!("tool '{namespace}.{name}'"),
            Self::NamespacedCustom { namespace, name } => {
                format!("custom tool '{namespace}.{name}'")
            }
        }
    }
}

/// Wrap raw freeform custom tool input text in `{"input": "..."}` JSON object arguments
/// required by function-only non-Responses upstreams (Gemini, Anthropic, OpenAI Chat, Bedrock).
pub fn wrap_custom_tool_input(raw_input: &str) -> String {
    serde_json::json!({ CUSTOM_TOOL_INPUT_FIELD: raw_input }).to_string()
}

/// Unwrap projected `{"input": "..."}` JSON function arguments back into raw freeform text.
///
/// Fallback order when an upstream model deviates from the projected schema:
/// 1. `{"input": "<str>"}` → `<str>`
/// 2. Single-key object `{"<any>": "<str>"}` → `<str>`
/// 3. Bare JSON string `"<str>"` → `<str>`
/// 4. Original string unchanged (lossless fallback).
pub fn unwrap_custom_tool_input(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) => unwrap_custom_tool_input_value(&value).unwrap_or_else(|| arguments.to_owned()),
        Err(_) => arguments.to_owned(),
    }
}

fn unwrap_custom_tool_input_value(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(input) = map.get(CUSTOM_TOOL_INPUT_FIELD).and_then(Value::as_str) {
                return Some(input.to_owned());
            }
            if map.len() == 1
                && let Some(only) = map.values().next().and_then(Value::as_str)
            {
                return Some(only.to_owned());
            }
            None
        }
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

fn custom_tool_to_spec(name: String, tool: CustomTool, ns_desc: Option<&str>) -> ToolSpec {
    let mut sections: Vec<String> = Vec::new();
    if let Some(desc) = merge_descriptions(ns_desc, tool.description.as_deref()) {
        sections.push(desc);
    }
    if let Some(grammar) = tool.grammar {
        let definition = grammar.definition.trim();
        if !definition.is_empty() {
            let syntax = grammar.syntax.trim();
            if syntax.is_empty() {
                sections.push(format!("Grammar:\n{definition}"));
            } else {
                sections.push(format!("Grammar ({syntax}):\n{definition}"));
            }
        }
    }
    sections.push(CUSTOM_TOOL_FREEFORM_HINT.to_owned());

    // Deliberately omit `additionalProperties` for Gemini functionDeclaration compatibility.
    ToolSpec {
        name,
        description: Some(sections.join("\n\n")),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Raw freeform text input for the tool."
                }
            },
            "required": ["input"]
        }),
        strict: None,
        defer_loading: tool.defer_loading,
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

/// Per-leg bidirectional projection table for flattened tool namespaces and
/// freeform custom tools projected to standard function tools.
#[derive(Debug, Clone, Default)]
pub struct NamespaceToolProjection {
    flat_to_origin: HashMap<String, (String, String)>,
    custom_tools: HashSet<String>,
}

impl NamespaceToolProjection {
    /// Borrow-only fast check before cloning an `Arc<AiRequest>`.
    pub fn needs_flattening(request: &AiRequest) -> bool {
        Self::needs_flattening_for(request, false)
    }

    /// Borrow-only fast check given whether the egress natively supports
    /// `ToolArgumentsFormat::PlainText` custom tools (`native_custom_tool`).
    pub fn needs_flattening_for(request: &AiRequest, native_custom_tool: bool) -> bool {
        request.parameters.native_tools.iter().any(|tool| {
            matches!(tool, NativeTool::Namespace(_))
                || (!native_custom_tool && matches!(tool, NativeTool::Custom(_)))
        }) || request.items.iter().any(|item| {
            item_namespace(item).is_some() || (!native_custom_tool && item.is_custom_tool_item())
        })
    }

    /// Flatten all `NativeTool::Namespace` and `NativeTool::Custom` declarations,
    /// historical namespaced/custom calls, and matching `tool_choice` references on
    /// `request` for a non-Responses egress leg.
    ///
    /// Returns `Ok(None)` when no flattened or custom tool projections are active.
    /// Fails closed on any flat-name collision or ambiguous `tool_choice`.
    pub fn flatten_request(request: &mut AiRequest) -> Result<Option<Self>, NamespaceToolError> {
        Self::flatten_request_for(request, false)
    }

    /// Flatten namespaced (and, unless `native_custom_tool` is true, custom) tools and
    /// historical calls on `request`.
    pub fn flatten_request_for(
        request: &mut AiRequest,
        native_custom_tool: bool,
    ) -> Result<Option<Self>, NamespaceToolError> {
        if !Self::needs_flattening_for(request, native_custom_tool) {
            return Ok(None);
        }

        let mut origins: HashMap<String, ToolOrigin> = HashMap::new();
        let mut flat_to_origin: HashMap<String, (String, String)> = HashMap::new();
        let mut local_to_flats: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut custom_tools: HashSet<String> = HashSet::new();

        // 1. Register plain top-level function tools first.
        if let Some(tools) = &request.tools {
            for tool in tools {
                origins
                    .entry(tool.name.clone())
                    .or_insert_with(|| ToolOrigin::Plain(tool.name.clone()));
            }
        }

        // 2. Extract and project NativeTool::Custom and NativeTool::Namespace members.
        let mut remaining_native_tools = Vec::with_capacity(request.parameters.native_tools.len());
        let mut flattened_tools: Vec<ToolSpec> = Vec::new();
        for native_tool in std::mem::take(&mut request.parameters.native_tools) {
            match native_tool {
                NativeTool::Custom(custom) => {
                    let name = custom.name.trim().to_owned();
                    if name.is_empty() {
                        return Err(NamespaceToolError::InvalidNamespace {
                            reason: "custom tool name must be non-empty".into(),
                        });
                    }
                    let origin = ToolOrigin::PlainCustom(name.clone());
                    if let Some(existing) = origins.get(&name) {
                        if existing != &origin {
                            return Err(NamespaceToolError::Collision {
                                flat_name: name,
                                existing: existing.describe(),
                                incoming: origin.describe(),
                            });
                        }
                        continue;
                    }
                    origins.insert(name.clone(), origin);
                    if native_custom_tool {
                        remaining_native_tools.push(NativeTool::Custom(custom));
                    } else {
                        custom_tools.insert(name.clone());
                        flattened_tools.push(custom_tool_to_spec(name, custom, None));
                    }
                }
                NativeTool::Namespace(namespace) => {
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
                        match member {
                            NamespaceMember::Function(mut spec) => {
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
                                    continue;
                                }
                                origins.insert(flat.clone(), origin);
                                flat_to_origin
                                    .insert(flat.clone(), (ns_name.clone(), local_name.clone()));
                                local_to_flats
                                    .entry(local_name)
                                    .or_default()
                                    .push((ns_name.clone(), flat.clone()));

                                spec.name = flat;
                                spec.description =
                                    merge_descriptions(ns_desc, spec.description.as_deref());
                                flattened_tools.push(spec);
                            }
                            NamespaceMember::Custom(mut custom) => {
                                let local_name = custom.name.trim().to_owned();
                                if local_name.is_empty() {
                                    return Err(NamespaceToolError::InvalidNamespace {
                                        reason: format!(
                                            "namespace '{ns_name}' contains a custom tool with empty name"
                                        ),
                                    });
                                }
                                let flat = flatten_tool_name(&ns_name, &local_name);
                                let origin = ToolOrigin::NamespacedCustom {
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
                                    continue;
                                }
                                origins.insert(flat.clone(), origin);
                                flat_to_origin
                                    .insert(flat.clone(), (ns_name.clone(), local_name.clone()));
                                local_to_flats
                                    .entry(local_name)
                                    .or_default()
                                    .push((ns_name.clone(), flat.clone()));
                                if native_custom_tool {
                                    custom.name = flat;
                                    custom.description =
                                        merge_descriptions(ns_desc, custom.description.as_deref());
                                    remaining_native_tools.push(NativeTool::Custom(custom));
                                } else {
                                    custom_tools.insert(flat.clone());
                                    flattened_tools
                                        .push(custom_tool_to_spec(flat, custom, ns_desc));
                                }
                            }
                        }
                    }
                }
                other => {
                    remaining_native_tools.push(other);
                }
            }
        }
        request.parameters.native_tools = remaining_native_tools;

        // 3. Flatten historical namespaced/custom tool calls and check plain calls for collisions.
        for item in &mut request.items {
            let item_is_custom = item.is_custom_tool_item();
            let ns_owned = item_namespace(item).map(str::to_owned);
            if let Some(ns_name) = ns_owned {
                if let Some(calls) = item.tool_calls.as_mut() {
                    for call in calls {
                        let is_custom = call.format.is_plain_text();
                        let flat = register_namespaced_history_call(
                            &ns_name,
                            &call.name,
                            is_custom,
                            &mut origins,
                            &mut flat_to_origin,
                        )?;
                        call.name = flat.clone();
                        if is_custom && !native_custom_tool {
                            call.arguments = wrap_custom_tool_input(&call.arguments);
                            call.format = ToolArgumentsFormat::Json;
                            custom_tools.insert(flat);
                        }
                    }
                }
                if let MessageContent::Blocks(blocks) = &mut item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { name, input, .. } = block {
                            let flat = register_namespaced_history_call(
                                &ns_name,
                                name,
                                item_is_custom,
                                &mut origins,
                                &mut flat_to_origin,
                            )?;
                            *name = flat.clone();
                            if item_is_custom && !native_custom_tool {
                                wrap_custom_tool_use_value(input);
                                custom_tools.insert(flat);
                            }
                        }
                    }
                }
                clear_item_namespace(item);
            } else {
                if let Some(calls) = item.tool_calls.as_mut() {
                    for call in calls {
                        let is_custom = call.format.is_plain_text();
                        check_plain_history_collision(&call.name, is_custom, &origins)?;
                        if is_custom && !native_custom_tool {
                            call.arguments = wrap_custom_tool_input(&call.arguments);
                            call.format = ToolArgumentsFormat::Json;
                            if !matches!(origins.get(&call.name), Some(ToolOrigin::Plain(_))) {
                                custom_tools.insert(call.name.clone());
                            }
                        }
                    }
                }
                if let MessageContent::Blocks(blocks) = &mut item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { name, input, .. } = block {
                            check_plain_history_collision(name, item_is_custom, &origins)?;
                            if item_is_custom && !native_custom_tool {
                                wrap_custom_tool_use_value(input);
                                if !matches!(origins.get(name), Some(ToolOrigin::Plain(_))) {
                                    custom_tools.insert(name.clone());
                                }
                            }
                        }
                    }
                }
            }
            if !native_custom_tool && item.is_custom_tool_output() {
                item.join_custom_tool_text();
                item.set_custom_tool_output(false);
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

        if flat_to_origin.is_empty() && custom_tools.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Self {
                flat_to_origin,
                custom_tools,
            }))
        }
    }

    /// Look up `(namespace, local_name)` for a flattened tool name.
    pub fn resolve(&self, flat_name: &str) -> Option<(&str, &str)> {
        self.flat_to_origin
            .get(flat_name)
            .map(|(ns, local)| (ns.as_str(), local.as_str()))
    }

    /// Returns true if `flat_name` corresponds to a projected freeform custom tool.
    pub fn is_custom(&self, flat_name: &str) -> bool {
        self.custom_tools.contains(flat_name)
    }

    /// Returns true if any projected name in the table starts with `prefix` (used only for
    /// rare split-chunk streaming tool names).
    pub fn has_flat_prefix(&self, prefix: &str) -> bool {
        !prefix.is_empty()
            && (self
                .flat_to_origin
                .keys()
                .any(|flat| flat.starts_with(prefix))
                || self
                    .custom_tools
                    .iter()
                    .any(|name| name.starts_with(prefix)))
    }

    /// Returns true if any projected name strictly extends `prefix`.
    fn has_strict_flat_prefix(&self, prefix: &str) -> bool {
        !prefix.is_empty()
            && (self
                .flat_to_origin
                .keys()
                .any(|flat| flat.len() > prefix.len() && flat.starts_with(prefix))
                || self
                    .custom_tools
                    .iter()
                    .any(|name| name.len() > prefix.len() && name.starts_with(prefix)))
    }

    /// Restore all flattened/custom tool calls inside a completed `AiResponse`.
    ///
    /// If a single assistant `AiItem` carries mixed blocks or multiple tool calls
    /// containing any restored namespaced or custom tool, it is split into order-preserving
    /// canonical items so each call carries its own independent metadata.
    pub fn restore_response(&self, response: &mut AiResponse) {
        if self.flat_to_origin.is_empty() && self.custom_tools.is_empty() {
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
        if self.flat_to_origin.is_empty() && self.custom_tools.is_empty() {
            return;
        }
        let mut restored_namespace: Option<String> = None;
        let mut multiple_namespaces = false;

        if let Some(calls) = item.tool_calls.as_mut() {
            for call in calls {
                let is_custom = self.is_custom(&call.name);
                if is_custom && !call.format.is_plain_text() {
                    call.arguments = unwrap_custom_tool_input(&call.arguments);
                    call.format = ToolArgumentsFormat::PlainText;
                }
                if let Some((ns, local)) = self.resolve(&call.name) {
                    call.name = local.to_owned();
                    record_single_namespace(&mut restored_namespace, &mut multiple_namespaces, ns);
                }
            }
        }
        if let MessageContent::Blocks(blocks) = &mut item.content {
            for block in blocks {
                if let ContentBlock::ToolUse { name, input, .. } = block {
                    let is_custom = self.is_custom(name);
                    if is_custom && let Some(unwrapped) = unwrap_custom_tool_input_value(input) {
                        *input = Value::String(unwrapped);
                    }
                    if let Some((ns, local)) = self.resolve(name) {
                        *name = local.to_owned();
                        record_single_namespace(
                            &mut restored_namespace,
                            &mut multiple_namespaces,
                            ns,
                        );
                    }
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
            .any(|call| {
                self.flat_to_origin.contains_key(&call.name)
                    || self.custom_tools.contains(&call.name)
            });
        if in_tool_calls {
            return true;
        }
        match &item.content {
            MessageContent::Blocks(blocks) => blocks.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolUse { name, .. }
                        if self.flat_to_origin.contains_key(name) || self.custom_tools.contains(name)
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
                                let is_custom = self.is_custom(&name);
                                let (ns, local) = match self.resolve(&name) {
                                    Some((ns, local)) => (Some(ns), local.to_owned()),
                                    None => (None, name),
                                };
                                let arguments = if is_custom {
                                    unwrap_custom_tool_input_value(&input)
                                        .unwrap_or_else(|| input.to_string())
                                } else {
                                    input.to_string()
                                };
                                let mut fc = AiItem::function_call(ToolCall {
                                    id,
                                    name: local,
                                    arguments,
                                    format: if is_custom {
                                        ToolArgumentsFormat::PlainText
                                    } else {
                                        ToolArgumentsFormat::Json
                                    },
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
                    let is_custom = self.is_custom(&call.name);
                    if is_custom && !call.format.is_plain_text() {
                        call.arguments = unwrap_custom_tool_input(&call.arguments);
                        call.format = ToolArgumentsFormat::PlainText;
                    }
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
    format: ToolArgumentsFormat,
}

/// Stateful per-attempt stream restorer that converts flattened/projected tool calls
/// back into `ToolCallNamespace` + local `ToolCallStart` (carrying `ToolArgumentsFormat`) /
/// unwrapped `ToolCallDelta` / `ToolCallComplete` / `ItemDone`.
#[derive(Debug)]
pub struct NamespaceStreamRestorer {
    projection: NamespaceToolProjection,
    pending_starts: BTreeMap<usize, PendingToolStart>,
    emitted_namespaces: HashSet<usize>,
    custom_unwrappers: BTreeMap<usize, CustomInputStreamUnwrapper>,
    custom_tool_ids: HashMap<String, usize>,
}

impl NamespaceStreamRestorer {
    pub fn new(projection: NamespaceToolProjection) -> Self {
        Self {
            projection,
            pending_starts: BTreeMap::new(),
            emitted_namespaces: HashSet::new(),
            custom_unwrappers: BTreeMap::new(),
            custom_tool_ids: HashMap::new(),
        }
    }

    pub fn projection(&self) -> &NamespaceToolProjection {
        &self.projection
    }

    pub fn push(&mut self, delta: AiStreamDelta) -> Vec<AiStreamDelta> {
        match delta {
            AiStreamDelta::ToolCallStart {
                index,
                id,
                name,
                format,
            } => {
                let mut pending = self
                    .pending_starts
                    .remove(&index)
                    .unwrap_or(PendingToolStart {
                        id: String::new(),
                        name: String::new(),
                        format,
                    });
                if pending.id.is_empty() && !id.is_empty() {
                    pending.id = id;
                }
                if format.is_plain_text() {
                    pending.format = format;
                }
                pending.name.push_str(&name);

                let is_exact = self.projection.resolve(&pending.name).is_some()
                    || self.projection.is_custom(&pending.name);
                if is_exact && !self.projection.has_strict_flat_prefix(&pending.name) {
                    return self.emit_pending(index, pending);
                }

                if self.projection.has_flat_prefix(&pending.name) {
                    self.pending_starts.insert(index, pending);
                    return Vec::new();
                }

                vec![AiStreamDelta::ToolCallStart {
                    index,
                    id: pending.id,
                    name: pending.name,
                    format: pending.format,
                }]
            }
            AiStreamDelta::ToolCallDelta { index, arguments } => {
                let mut out = self.flush_index(index);
                if let Some(unwrapper) = self.custom_unwrappers.get_mut(&index) {
                    let decoded = unwrapper.push(&arguments);
                    if !decoded.is_empty() {
                        out.push(AiStreamDelta::ToolCallDelta {
                            index,
                            arguments: decoded,
                        });
                    }
                } else {
                    out.push(AiStreamDelta::ToolCallDelta { index, arguments });
                }
                out
            }
            AiStreamDelta::ToolCallComplete {
                index,
                mut tool_call,
            } => {
                let mut out = Vec::with_capacity(3);
                let _ = self.pending_starts.remove(&index);
                self.custom_tool_ids.remove(tool_call.id.as_str());
                let removed_unwrapper = self.custom_unwrappers.remove(&index);
                let had_unwrapper = removed_unwrapper.is_some();
                if let Some(unwrapper) = removed_unwrapper
                    && let Some(rem) = unwrapper.finish()
                    && !rem.is_empty()
                {
                    out.push(AiStreamDelta::ToolCallDelta {
                        index,
                        arguments: rem,
                    });
                }
                let is_custom = self.projection.is_custom(&tool_call.name) || had_unwrapper;
                if is_custom && !tool_call.format.is_plain_text() {
                    tool_call.arguments = unwrap_custom_tool_input(&tool_call.arguments);
                    tool_call.format = ToolArgumentsFormat::PlainText;
                }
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
                // `ItemDone.index` is the output-item index, not the tool-call index space:
                // only flush/remove custom unwrappers for tool calls actually completed in
                // this item (matched by `call.id`).
                let mut out = Vec::new();
                for call in item.tool_calls.iter().flatten() {
                    if let Some(tool_index) = self.custom_tool_ids.remove(call.id.as_str()) {
                        out.extend(self.flush_index(tool_index));
                        if let Some(unwrapper) = self.custom_unwrappers.remove(&tool_index)
                            && let Some(rem) = unwrapper.finish()
                            && !rem.is_empty()
                        {
                            out.push(AiStreamDelta::ToolCallDelta {
                                index: tool_index,
                                arguments: rem,
                            });
                        }
                    }
                }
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
        let unwrappers = std::mem::take(&mut self.custom_unwrappers);
        self.custom_tool_ids.clear();
        let mut out = Vec::with_capacity(pending.len() + unwrappers.len());
        for (index, start) in pending {
            out.extend(self.emit_pending(index, start));
        }
        for (index, unwrapper) in unwrappers {
            if let Some(rem) = unwrapper.finish()
                && !rem.is_empty()
            {
                out.push(AiStreamDelta::ToolCallDelta {
                    index,
                    arguments: rem,
                });
            }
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
        let is_custom = self.projection.is_custom(&start.name);
        let resolved = self
            .projection
            .resolve(&start.name)
            .map(|(ns, local)| (ns.to_owned(), local.to_owned()));

        let mut out = Vec::with_capacity(2);
        let format = if is_custom {
            if !start.format.is_plain_text() {
                if !start.id.is_empty() {
                    self.custom_tool_ids.insert(start.id.clone(), index);
                }
                self.custom_unwrappers
                    .entry(index)
                    .or_insert_with(CustomInputStreamUnwrapper::new);
            }
            ToolArgumentsFormat::PlainText
        } else {
            start.format
        };
        let emitted_name = if let Some((ns, local)) = resolved {
            if self.emitted_namespaces.insert(index) {
                out.push(AiStreamDelta::ToolCallNamespace {
                    index,
                    namespace: ns,
                });
            }
            local
        } else {
            start.name
        };
        out.push(AiStreamDelta::ToolCallStart {
            index,
            id: start.id,
            name: emitted_name,
            format,
        });
        out
    }
}

/// Incremental JSON string extractor for streaming projected custom tool arguments
/// (`{"input": "<escaped freeform text>"}` → raw freeform deltas).
///
/// Streams unescaped characters immediately once `{"input":"` is recognized, handles
/// arbitrary chunk splits across escape sequences and UTF-16 surrogate pairs, and falls
/// back losslessly to whole-payload `unwrap_custom_tool_input` if the upstream emits
/// an unexpected JSON shape (e.g. a different key name or extra leading keys).
#[derive(Debug)]
enum CustomInputStreamUnwrapper {
    SeekingPrefix(String),
    Streaming(JsonStringUnescaper),
    Done,
    Fallback(String),
}

impl CustomInputStreamUnwrapper {
    fn new() -> Self {
        Self::SeekingPrefix(String::new())
    }

    fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        match self {
            Self::SeekingPrefix(buf) => {
                buf.push_str(chunk);
                match scan_input_value_prefix(buf) {
                    PrefixScan::NeedMore => String::new(),
                    PrefixScan::Matched { value_offset } => {
                        let tail = buf[value_offset..].to_owned();
                        let mut unescaper = JsonStringUnescaper::default();
                        let (out, finished) = unescaper.push(&tail);
                        *self = if finished {
                            Self::Done
                        } else {
                            Self::Streaming(unescaper)
                        };
                        out
                    }
                    PrefixScan::Mismatch => {
                        let raw = std::mem::take(buf);
                        *self = Self::Fallback(raw);
                        String::new()
                    }
                }
            }
            Self::Streaming(unescaper) => {
                let (out, finished) = unescaper.push(chunk);
                if finished {
                    *self = Self::Done;
                }
                out
            }
            Self::Done => String::new(),
            Self::Fallback(buf) => {
                buf.push_str(chunk);
                String::new()
            }
        }
    }

    fn finish(self) -> Option<String> {
        match self {
            Self::SeekingPrefix(buf) | Self::Fallback(buf) if !buf.is_empty() => {
                Some(unwrap_custom_tool_input(&buf))
            }
            Self::Streaming(unescaper) => {
                let rem = unescaper.finish();
                (!rem.is_empty()).then_some(rem)
            }
            _ => None,
        }
    }
}

enum PrefixScan {
    NeedMore,
    Matched { value_offset: usize },
    Mismatch,
}

/// Match `^\s*\{\s*"input"\s*:\s*"` incrementally.
fn scan_input_value_prefix(buf: &str) -> PrefixScan {
    let bytes = buf.as_bytes();
    let mut i = 0;
    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };

    skip_ws(&mut i);
    if i >= bytes.len() {
        return PrefixScan::NeedMore;
    }
    if bytes[i] != b'{' {
        return PrefixScan::Mismatch;
    }
    i += 1;

    skip_ws(&mut i);
    const KEY: &[u8] = b"\"input\"";
    let avail = bytes.len() - i;
    let cmp_len = avail.min(KEY.len());
    if bytes[i..i + cmp_len] != KEY[..cmp_len] {
        return PrefixScan::Mismatch;
    }
    if avail < KEY.len() {
        return PrefixScan::NeedMore;
    }
    i += KEY.len();

    skip_ws(&mut i);
    if i >= bytes.len() {
        return PrefixScan::NeedMore;
    }
    if bytes[i] != b':' {
        return PrefixScan::Mismatch;
    }
    i += 1;

    skip_ws(&mut i);
    if i >= bytes.len() {
        return PrefixScan::NeedMore;
    }
    if bytes[i] != b'"' {
        return PrefixScan::Mismatch;
    }
    PrefixScan::Matched {
        value_offset: i + 1,
    }
}

#[derive(Debug, Default)]
struct JsonStringUnescaper {
    mode: UnescapeMode,
    pending_high_surrogate: Option<u16>,
}

#[derive(Debug, Default)]
enum UnescapeMode {
    #[default]
    Normal,
    Escaped,
    Unicode {
        hex: [u8; 4],
        len: usize,
    },
}

impl JsonStringUnescaper {
    fn push(&mut self, chunk: &str) -> (String, bool) {
        let mut out = String::with_capacity(chunk.len());
        for ch in chunk.chars() {
            match &mut self.mode {
                UnescapeMode::Normal => match ch {
                    '"' => {
                        self.flush_surrogate(&mut out);
                        return (out, true);
                    }
                    '\\' => {
                        self.mode = UnescapeMode::Escaped;
                    }
                    other => {
                        self.flush_surrogate(&mut out);
                        out.push(other);
                    }
                },
                UnescapeMode::Escaped => match ch {
                    'u' => {
                        self.mode = UnescapeMode::Unicode {
                            hex: [0; 4],
                            len: 0,
                        };
                    }
                    simple => {
                        self.flush_surrogate(&mut out);
                        match simple {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            '/' => out.push('/'),
                            'b' => out.push('\u{0008}'),
                            'f' => out.push('\u{000C}'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => {
                                out.push('\\');
                                out.push(other);
                            }
                        }
                        self.mode = UnescapeMode::Normal;
                    }
                },
                UnescapeMode::Unicode { hex, len } => {
                    if ch.is_ascii_hexdigit() {
                        hex[*len] = ch as u8;
                        *len += 1;
                        if *len == 4 {
                            let code = parse_hex4(*hex);
                            self.mode = UnescapeMode::Normal;
                            self.push_utf16_unit(code, &mut out);
                        }
                    } else {
                        // Malformed \u escape: flush raw prefix and continue cleanly.
                        let prefix = std::str::from_utf8(&hex[..*len]).unwrap_or("").to_owned();
                        self.mode = UnescapeMode::Normal;
                        self.flush_surrogate(&mut out);
                        out.push_str("\\u");
                        out.push_str(&prefix);
                        if ch == '"' {
                            return (out, true);
                        } else if ch == '\\' {
                            self.mode = UnescapeMode::Escaped;
                        } else {
                            out.push(ch);
                        }
                    }
                }
            }
        }
        (out, false)
    }

    fn finish(mut self) -> String {
        let mut out = String::new();
        self.flush_surrogate(&mut out);
        match self.mode {
            UnescapeMode::Normal => {}
            UnescapeMode::Escaped => out.push('\\'),
            UnescapeMode::Unicode { hex, len } => {
                out.push_str("\\u");
                if let Ok(prefix) = std::str::from_utf8(&hex[..len]) {
                    out.push_str(prefix);
                }
            }
        }
        out
    }

    fn flush_surrogate(&mut self, out: &mut String) {
        if self.pending_high_surrogate.take().is_some() {
            out.push('\u{FFFD}');
        }
    }

    fn push_utf16_unit(&mut self, unit: u16, out: &mut String) {
        if let Some(high) = self.pending_high_surrogate.take() {
            if (0xDC00..=0xDFFF).contains(&unit) {
                let cp = 0x10000 + (((high as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                return;
            }
            out.push('\u{FFFD}');
        }
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high_surrogate = Some(unit);
        } else {
            out.push(char::from_u32(unit as u32).unwrap_or('\u{FFFD}'));
        }
    }
}

fn parse_hex4(bytes: [u8; 4]) -> u16 {
    let mut value = 0u16;
    for byte in bytes {
        let nibble = match byte {
            b'0'..=b'9' => (byte - b'0') as u16,
            b'a'..=b'f' => (byte - b'a' + 10) as u16,
            b'A'..=b'F' => (byte - b'A' + 10) as u16,
            _ => 0,
        };
        value = (value << 4) | nibble;
    }
    value
}

fn wrap_custom_tool_use_value(input: &mut Value) {
    match input {
        Value::String(text) => {
            *input = serde_json::json!({ CUSTOM_TOOL_INPUT_FIELD: text.clone() });
        }
        Value::Object(map)
            if map
                .get(CUSTOM_TOOL_INPUT_FIELD)
                .is_some_and(Value::is_string) => {}
        other => {
            *other = serde_json::json!({ CUSTOM_TOOL_INPUT_FIELD: other.to_string() });
        }
    }
}

fn register_namespaced_history_call(
    ns_name: &str,
    local_name: &str,
    is_custom: bool,
    origins: &mut HashMap<String, ToolOrigin>,
    flat_to_origin: &mut HashMap<String, (String, String)>,
) -> Result<String, NamespaceToolError> {
    let flat = flatten_tool_name(ns_name, local_name);
    let origin = if is_custom {
        ToolOrigin::NamespacedCustom {
            namespace: ns_name.to_owned(),
            name: local_name.to_owned(),
        }
    } else {
        ToolOrigin::Namespaced {
            namespace: ns_name.to_owned(),
            name: local_name.to_owned(),
        }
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
    is_custom: bool,
    origins: &HashMap<String, ToolOrigin>,
) -> Result<(), NamespaceToolError> {
    if let Some(existing @ (ToolOrigin::Namespaced { .. } | ToolOrigin::NamespacedCustom { .. })) =
        origins.get(call_name)
    {
        let incoming = if is_custom {
            ToolOrigin::PlainCustom(call_name.to_owned())
        } else {
            ToolOrigin::Plain(call_name.to_owned())
        };
        return Err(NamespaceToolError::Collision {
            flat_name: call_name.to_owned(),
            existing: existing.describe(),
            incoming: incoming.describe(),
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
    if matches!(
        origins.get(name),
        Some(ToolOrigin::Plain(_) | ToolOrigin::PlainCustom(_))
    ) {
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

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, &word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(word);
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
                ToolCall::json(
                    "call_1",
                    "multi_agent_v1__spawn_agent",
                    "{\"message\":\"hi\"}",
                ),
                ToolCall::json("call_2", "mcp__github__search", "{\"q\":\"codex\"}"),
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
            format: ToolArgumentsFormat::Json,
        });
        assert!(d1.is_empty(), "partial prefix waits for completion");
        let d2 = restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: String::new(),
            name: "spawn_agent".into(),
            format: ToolArgumentsFormat::Json,
        });
        assert_eq!(d2.len(), 2);
        assert!(matches!(
            &d2[0],
            AiStreamDelta::ToolCallNamespace { index: 0, namespace } if namespace == "multi_agent_v1"
        ));
        assert!(matches!(
            &d2[1],
            AiStreamDelta::ToolCallStart { index: 0, id, name, format: ToolArgumentsFormat::Json }
                if id == "call_s1" && name == "spawn_agent"
        ));
    }

    #[test]
    fn custom_tool_projection_wraps_history_and_unwraps_buffered_and_streamed_calls() {
        use stravia_runtime_contract::protocol::ir::ToolGrammar;

        let patch_text = "*** Begin Patch\n*** Update File: foo.rs\n@@\n-a\n+b\n*** End Patch";
        let hist_call = AiItem::function_call(ToolCall::plain_text(
            "call_patch_1",
            "apply_patch",
            patch_text,
        ));
        let mut hist_out = AiItem {
            role: Role::Tool,
            content: MessageContent::Text("Success".to_owned().into()),
            tool_calls: None,
            tool_call_id: Some("call_patch_1".into()),
            meta: None,
        };
        hist_out.set_custom_tool_output(true);

        let mut req = AiRequest::new("gemini-2.5-pro", vec![hist_call, hist_out]);
        req.parameters
            .native_tools
            .push(NativeTool::Custom(CustomTool {
                name: "apply_patch".into(),
                description: Some("Edit files using V4A diff".into()),
                defer_loading: None,
                grammar: Some(ToolGrammar {
                    syntax: "lark".into(),
                    definition: "start: /\\*\\*\\* Begin Patch/".into(),
                }),
            }));
        req.parameters
            .native_tools
            .push(NativeTool::Namespace(ToolNamespace {
                name: "fs".into(),
                description: Some("Filesystem".into()),
                tools: vec![NamespaceMember::Custom(CustomTool {
                    name: "write_patch".into(),
                    description: Some("Apply scoped patch".into()),
                    defer_loading: None,
                    grammar: None,
                })],
            }));
        req.tool_choice = Some(ToolChoice::Named {
            name: "apply_patch".into(),
        });

        let proj = NamespaceToolProjection::flatten_request(&mut req)
            .expect("flatten succeeds")
            .expect("projection active");

        // Native tools removed and projected to function ToolSpecs without additionalProperties.
        assert!(req.parameters.native_tools.is_empty());
        let tools = req.tools.as_ref().expect("tools populated");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "apply_patch");
        assert!(tools[0].parameters.get("additionalProperties").is_none());
        assert_eq!(tools[0].parameters["required"], json!(["input"]));
        assert!(
            tools[0]
                .description
                .as_deref()
                .unwrap()
                .contains("Grammar (lark):")
        );
        assert_eq!(tools[1].name, "fs__write_patch");
        assert!(tools[1].parameters.get("additionalProperties").is_none());

        // Historical custom_tool_call arguments wrapped into JSON object; custom markers cleared.
        assert!(!req.items[0].is_custom_tool_item());
        assert!(!req.items[1].is_custom_tool_item());
        let wrapped: Value =
            serde_json::from_str(&req.items[0].function_call_ref().unwrap().arguments)
                .expect("wrapped arguments must be valid JSON object");
        assert_eq!(wrapped, json!({ "input": patch_text }));

        // Buffered response restoration splits mixed item and restores custom + namespace metadata.
        let mut resp = AiResponse::new("resp_c1", "gemini-2.5-pro");
        resp.items.push(AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "Patching".to_owned().into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_2".into(),
                    name: "apply_patch".into(),
                    input: json!({ "input": patch_text }),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call_3".into(),
                    name: "fs__write_patch".into(),
                    input: json!({ "input": "scoped raw" }),
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
        proj.restore_response(&mut resp);
        assert_eq!(resp.items.len(), 3);
        assert!(resp.items[1].is_custom_tool_item());
        assert_eq!(
            resp.items[1].function_call_ref().unwrap().arguments,
            patch_text
        );
        assert!(resp.items[2].is_custom_tool_item());
        assert_eq!(item_namespace(&resp.items[2]), Some("fs"));
        assert_eq!(
            resp.items[2].function_call_ref().unwrap().name,
            "write_patch"
        );
        assert_eq!(
            resp.items[2].function_call_ref().unwrap().arguments,
            "scoped raw"
        );

        // Streaming restoration: incremental JSON string unescaping across split escapes & surrogate pairs.
        let mut restorer = proj.clone().into_stream_restorer();
        let start_deltas = restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_s".into(),
            name: "apply_patch".into(),
            format: ToolArgumentsFormat::Json,
        });
        assert!(matches!(
            start_deltas.as_slice(),
            [AiStreamDelta::ToolCallStart {
                index: 0,
                id,
                name,
                format: ToolArgumentsFormat::PlainText,
            }] if id == "call_s" && name == "apply_patch"
        ));

        let chunks = [
            "{\"in",
            "put\": \"line1\\",
            "n\\\"q\\\"\\uD83D",
            "\\uDE00\\t\\\\end\"}",
        ];
        let mut streamed = String::new();
        for chunk in chunks {
            for delta in restorer.push(AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: chunk.into(),
            }) {
                if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                    streamed.push_str(&arguments);
                }
            }
        }
        for delta in restorer.finish() {
            if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                streamed.push_str(&arguments);
            }
        }
        assert_eq!(streamed, "line1\n\"q\"😀\t\\end");

        // Fallback streaming when model deviates from `"input"` key name.
        let mut fallback_restorer = proj.into_stream_restorer();
        let _ = fallback_restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: "call_fb".into(),
            name: "apply_patch".into(),
            format: ToolArgumentsFormat::Json,
        });
        let mut fb_text = String::new();
        for chunk in ["{\"patch\": \"hi\\n", "there\"}"] {
            for delta in fallback_restorer.push(AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: chunk.into(),
            }) {
                if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                    fb_text.push_str(&arguments);
                }
            }
        }
        assert!(fb_text.is_empty(), "fallback buffers until completion");
        for delta in fallback_restorer.finish() {
            if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                fb_text.push_str(&arguments);
            }
        }
        assert_eq!(fb_text, "hi\nthere");
    }

    #[test]
    fn custom_tool_collision_with_plain_function_fails_closed() {
        let mut req = AiRequest::new("gemini-2.5-pro", vec![]);
        req.tools = Some(vec![ToolSpec {
            name: "apply_patch".into(),
            description: None,
            parameters: json!({"type": "object"}),
            strict: None,
            defer_loading: None,
        }]);
        req.parameters
            .native_tools
            .push(NativeTool::Custom(CustomTool {
                name: "apply_patch".into(),
                description: None,
                defer_loading: None,
                grammar: None,
            }));
        let err = NamespaceToolProjection::flatten_request(&mut req)
            .expect_err("custom tool colliding with plain function must fail closed");
        assert_eq!(err.error_code(), "tool_namespace_collision");
    }

    #[test]
    fn namespace_stream_restorer_flushes_fallback_on_complete_and_preserves_truncated_escapes() {
        let mut req = AiRequest::new("claude-sonnet-4-6", vec![]);
        req.parameters
            .native_tools
            .push(NativeTool::Custom(CustomTool {
                name: "apply_patch".into(),
                description: None,
                defer_loading: None,
                grammar: None,
            }));
        let proj = NamespaceToolProjection::flatten_request(&mut req)
            .expect("flatten")
            .expect("projection");

        // 1. ToolCallComplete must flush buffered Fallback payload before completing.
        let mut restorer = proj.clone().into_stream_restorer();
        let _ = restorer.push(AiStreamDelta::ToolCallStart {
            index: 0,
            id: "c_fb".into(),
            name: "apply_patch".into(),
            format: ToolArgumentsFormat::Json,
        });
        assert!(
            restorer
                .push(AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: r#"{"meta":1,"input":"hello"}"#.into(),
                })
                .is_empty()
        );
        let completed = restorer.push(AiStreamDelta::ToolCallComplete {
            index: 0,
            tool_call: ToolCall {
                id: "c_fb".into(),
                name: "apply_patch".into(),
                arguments: r#"{"meta":1,"input":"hello"}"#.into(),
                format: ToolArgumentsFormat::Json,
            },
        });
        assert!(
            completed.iter().any(|d| matches!(
                d,
                AiStreamDelta::ToolCallDelta { index: 0, arguments } if arguments == "hello"
            )),
            "ToolCallComplete must flush buffered Fallback delta: {completed:?}"
        );

        // 2. JsonStringUnescaper::finish preserves truncated `\` and `\u12` tails.
        let mut u1 = JsonStringUnescaper::default();
        let (mut out1, _) = u1.push(r#"abc\"#);
        out1.push_str(&u1.finish());
        assert_eq!(out1, r#"abc\"#);

        let mut u2 = JsonStringUnescaper::default();
        let (mut out2, _) = u2.push(r#"abc\u12"#);
        out2.push_str(&u2.finish());
        assert_eq!(out2, r#"abc\u12"#);
    }
}
