use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_protocol_contract::protocol::ir::{
    AiRequest, AiResponse, ContentBlock, MessageContent, Role,
};
use stravia_vendor_sdk::{
    PluginError, ProviderSnapshot,
    state::{self, Cell, Error, Scope},
};

const KEY: &str = "antigravity-lifecycle-v1";
const MAX_SIGNED_TURNS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignedTurnDigest {
    pub signature_hash: [u8; 32],
    pub thinking_hash: Option<[u8; 32]>,
    pub visible_hash: Option<[u8; 32]>,
    pub calls_hash: Option<[u8; 32]>,
    #[serde(default)]
    pub origin_claude: Option<bool>,
}

pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

pub(crate) fn hash_nonempty_text(text: &str) -> Option<[u8; 32]> {
    (!text.is_empty()).then(|| sha256_bytes(text.as_bytes()))
}

pub(crate) fn hash_canonical_calls(calls: &[(String, Value)]) -> Option<[u8; 32]> {
    if calls.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    for (name, args) in calls {
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        let mut normalized = args.clone();
        normalized.sort_all_objects();
        let encoded = serde_json::to_vec(&normalized).unwrap_or_default();
        hasher.update((encoded.len() as u64).to_le_bytes());
        hasher.update(&encoded);
    }
    Some(hasher.finalize().into())
}

fn response_signed_turn_digests(
    response: &AiResponse,
    origin_claude: Option<bool>,
) -> Vec<SignedTurnDigest> {
    let mut signatures = Vec::new();
    let mut thinking_text = String::new();
    let mut visible_text = String::new();
    let mut calls: Vec<(String, Value)> = Vec::new();
    let mut seen_call_ids = std::collections::BTreeSet::new();

    for item in &response.items {
        if item.role != Role::Assistant {
            continue;
        }
        if let Some(tool_calls) = &item.tool_calls {
            for call in tool_calls {
                seen_call_ids.insert(call.id.as_str());
                let args = if call.format.is_plain_text() {
                    serde_json::json!({ "input": call.arguments })
                } else {
                    serde_json::from_str::<Value>(&call.arguments)
                        .unwrap_or_else(|_| serde_json::json!({}))
                };
                calls.push((call.name.clone(), args));
            }
        }
        match &item.content {
            MessageContent::Text(text) => visible_text.push_str(text),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => visible_text.push_str(text),
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                        } => {
                            thinking_text.push_str(thinking);
                            if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                                signatures.push(sig.to_owned());
                            }
                        }
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content,
                            ..
                        } => {
                            for part in summary.iter().chain(content.iter()) {
                                thinking_text.push_str(part);
                            }
                            if let Some(sig) =
                                encrypted_content.as_deref().filter(|s| !s.is_empty())
                            {
                                signatures.push(sig.to_owned());
                            }
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        }
                        | ContentBlock::ServerToolUse {
                            id, name, input, ..
                        } if seen_call_ids.insert(id.as_str()) => {
                            calls.push((name.clone(), input.clone()));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if signatures.is_empty() {
        return Vec::new();
    }
    let thinking_hash = hash_nonempty_text(&thinking_text);
    let visible_hash = hash_nonempty_text(&visible_text);
    let calls_hash = hash_canonical_calls(&calls);
    let mut seen_sigs = std::collections::BTreeSet::new();
    signatures
        .into_iter()
        .filter_map(|sig| {
            let signature_hash = sha256_bytes(sig.as_bytes());
            seen_sigs
                .insert(signature_hash)
                .then_some(SignedTurnDigest {
                    signature_hash,
                    thinking_hash,
                    visible_hash,
                    calls_hash,
                    origin_claude,
                })
        })
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingTool {
    id: String,
    prior_results: usize,
    history_results: usize,
    generation: String,
}

fn deserialize_u64_or_default<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or(0))
}

#[derive(Clone, Serialize, Deserialize)]
struct Generation {
    id: String,
    host_index: u64,
    #[serde(deserialize_with = "deserialize_u64_or_default")]
    ordinal: u64,
    #[serde(deserialize_with = "deserialize_u64_or_default")]
    input_step: u64,
    finished: bool,
    #[serde(default)]
    claude: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Fork {
    fork_source_cascade_id: uuid::Uuid,
    fork_boundary_step_index: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct State {
    version: u8,
    trajectory_id: uuid::Uuid,
    /// Client-side conversation ID used only to verify atomic cell integrity.
    cascade_id: String,
    /// 同一上游会话段内切模型不变；跨连接切入或从 checkpoint 分叉时轮换。
    /// `None` only when deserializing legacy v1 state written before this field existed.
    #[serde(default)]
    upstream_cascade_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fork: Option<Fork>,
    window_id: String,
    logical_turn_id: String,
    last_execution_id: Option<String>,
    #[serde(deserialize_with = "deserialize_u64_or_default")]
    generations: u64,
    #[serde(deserialize_with = "deserialize_u64_or_default")]
    step: u64,
    used_claude: bool,
    used_claude_conservative: bool,
    used_non_gemini_model: bool,
    current: Option<Generation>,
    pending_tools: Vec<PendingTool>,
    #[serde(default)]
    transport_affinity: Option<String>,
    #[serde(default)]
    rotated_admission_id: Option<String>,
    #[serde(default)]
    signed_turns: Vec<SignedTurnDigest>,
}

pub(crate) struct Input {
    cascade: String,
    window: String,
    logical: String,
    turn: String,
    host_index: u64,
    mixed_providers: bool,
    provider_changed: Option<bool>,
    branched: bool,
    explicit_fork: bool,
    transport_affinity: Option<String>,
    admission_id: Option<String>,
    history_has_prior_turns: bool,
    history_steps_hint: u64,
    result_counts: std::collections::BTreeMap<String, usize>,
    claude: bool,
    api_known: bool,
    google: bool,
}

pub(crate) struct Labels {
    // 只携带固定枚举文案；CAS 成功后才由调用方记录，避免冲突重试产生虚假轮换。
    pub session_event: Option<&'static str>,
    pub request_id: String,
    pub cascade_id: String,
    pub fork: Option<Fork>,
    pub trajectory_id: uuid::Uuid,
    pub last_step_index: u64,
    pub last_execution_id: Option<String>,
    pub used_claude: bool,
    pub used_claude_conservative: bool,
    pub used_non_gemini_model: bool,
    pub signed_turns: Vec<SignedTurnDigest>,
}

impl Input {
    pub fn new(
        provider: &ProviderSnapshot,
        request: &AiRequest,
        api: Option<&Value>,
        model: Option<&Value>,
    ) -> Result<Self, PluginError> {
        let meta = &provider.operation_metadata;
        let required = |name: &str| {
            meta.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    crate::wire::invalid("Antigravity requires trusted lifecycle metadata")
                })
        };
        let cascade = required("client_conversation_id")?;
        let window = required("context_window_id")?;
        let logical = required("logical_turn_id")?;
        let turn = required("model_turn_id")?;
        let host_index = meta
            .get("model_turn_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                crate::wire::invalid("Antigravity requires trusted lifecycle metadata")
            })?;
        let mixed_providers = meta
            .get("model_turn_mixed_providers")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                crate::wire::invalid("Antigravity requires trusted lifecycle metadata")
            })?;
        let branched = meta
            .get("atomic_lineage_branched")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let admission_id = meta
            .get("atomic_admission_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut result_counts = std::collections::BTreeMap::new();
        let mut history_has_prior_turns = false;
        let mut step_count = 0u64;
        let mut in_assistant_turn = false;
        for item in &request.items {
            let mut item_tool_results = 0u64;
            let mut item_has_non_tool_content = false;
            if let Some(id) = &item.tool_call_id {
                *result_counts.entry(id.to_string()).or_insert(0) += 1;
                item_tool_results += 1;
            }
            match &item.content {
                MessageContent::Text(text) => {
                    if !text.is_empty() && item.tool_call_id.is_none() {
                        item_has_non_tool_content = true;
                    }
                }
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        if let ContentBlock::ToolResult { tool_use_id, .. }
                        | ContentBlock::ServerToolResult { tool_use_id, .. } = block
                        {
                            if item.tool_call_id.as_ref() != Some(tool_use_id) {
                                *result_counts.entry(tool_use_id.to_string()).or_insert(0) += 1;
                                item_tool_results += 1;
                            }
                        } else {
                            item_has_non_tool_content = true;
                        }
                    }
                }
            }
            match item.role {
                Role::System | Role::Developer => {}
                Role::Assistant => {
                    history_has_prior_turns = true;
                    if !in_assistant_turn {
                        step_count = step_count.saturating_add(1);
                        in_assistant_turn = true;
                    }
                }
                Role::Tool => {
                    in_assistant_turn = false;
                    step_count = step_count.saturating_add(item_tool_results.max(1));
                }
                Role::User => {
                    in_assistant_turn = false;
                    step_count = step_count.saturating_add(item_tool_results);
                    if item_has_non_tool_content || item_tool_results == 0 {
                        step_count = step_count.saturating_add(1);
                    }
                }
            }
        }
        let history_steps_hint = step_count.saturating_sub(1);
        let google = model.is_some_and(crate::selector::google);
        let anthropic = model.is_some_and(crate::selector::anthropic);
        Ok(Self {
            cascade,
            window,
            logical,
            turn,
            host_index,
            mixed_providers,
            provider_changed: meta
                .get("model_turn_provider_changed")
                .and_then(Value::as_bool),
            branched,
            explicit_fork: meta
                .get("forked_from_thread_transport_affinity")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            transport_affinity: meta
                .get("transport_affinity")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            admission_id,
            history_has_prior_turns,
            history_steps_hint,
            result_counts,
            api_known: api.is_some_and(|v| v.as_i64().is_some() || v.as_str().is_some()),
            claude: anthropic
                || api.is_some_and(|v| {
                    v.as_i64() == Some(26) || v.as_str() == Some("API_PROVIDER_ANTHROPIC_VERTEX")
                }),
            google,
        })
    }
}

impl State {
    fn new(input: &Input, trajectory_id: uuid::Uuid, upstream_cascade_id: uuid::Uuid) -> Self {
        Self {
            version: 1,
            trajectory_id,
            cascade_id: input.cascade.clone(),
            upstream_cascade_id: Some(upstream_cascade_id),
            fork: None,
            window_id: input.window.clone(),
            logical_turn_id: input.logical.clone(),
            last_execution_id: None,
            generations: 0,
            step: if input.history_has_prior_turns {
                input.history_steps_hint
            } else {
                0
            },
            // 新轨迹没有上一条 generator metadata；导入的 assistant 只证明步数，
            // 不等价于已生成过且缺少模型标志。当前模型由 begin 统一累计。
            used_claude: false,
            used_claude_conservative: false,
            used_non_gemini_model: false,
            current: None,
            pending_tools: Vec::new(),
            transport_affinity: input.transport_affinity.clone(),
            rotated_admission_id: input.branched.then(|| input.admission_id.clone()).flatten(),
            signed_turns: Vec::new(),
        }
    }
    fn effective_upstream_cascade_id(&self) -> String {
        self.upstream_cascade_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| self.cascade_id.clone())
    }
    fn begin_with_rotator(
        &mut self,
        input: &Input,
        next_ids: &mut impl FnMut() -> (uuid::Uuid, uuid::Uuid),
    ) -> Result<Labels, PluginError> {
        if self.version != 1 || self.cascade_id != input.cascade {
            return Err(crate::wire::invalid("invalid Antigravity lifecycle state"));
        }
        let mut session_event = if self.upstream_cascade_id.is_none() {
            Some("event=upstream_session action=fallback reason=legacy_missing_id")
        } else if self.current.is_none() {
            Some("event=upstream_session action=create reason=first_session")
        } else {
            None
        };
        let retry = self.current.as_ref().is_some_and(|g| g.id == input.turn);
        if retry
            && (self.logical_turn_id != input.logical
                || self.window_id != input.window
                || self
                    .current
                    .as_ref()
                    .is_some_and(|g| g.host_index != input.host_index))
        {
            return Err(crate::wire::invalid(
                "inconsistent Antigravity model turn identity",
            ));
        }
        if !retry
            && self
                .current
                .as_ref()
                .is_some_and(|g| input.host_index <= g.host_index)
        {
            return Err(stravia_vendor_common::common::plugin_error(
                stravia_vendor_sdk::ErrorKind::Cancelled,
                "Antigravity model turn was superseded",
            ));
        }
        // 旧宿主只能表示尝试过多个连接；新版宿主按实际发布的结果判定切换。
        let legacy_mixed = input.provider_changed.is_none() && input.mixed_providers;
        if legacy_mixed {
            self.pending_tools.clear();
        }
        if !retry {
            if input.provider_changed == Some(true) && self.current.is_some() {
                let (trajectory, cascade) = next_ids();
                session_event =
                    Some("event=upstream_session action=rotate reason=provider_changed");
                let mut fresh = Self::new(input, trajectory, cascade);
                // 同一连接的历史签名仍需验篡改和模型来源；不继承旧会话计数或工具。
                fresh.signed_turns = std::mem::take(&mut self.signed_turns);
                *self = fresh;
            }
            // 同一 admission 的重试和后续 dispatch 共用第一次轮换的身份。
            let already_rotated = input
                .admission_id
                .as_deref()
                .is_some_and(|id| self.rotated_admission_id.as_deref() == Some(id));
            // 来源线程会随子线程持续传入；只有亲和切换的首轮才是 ACP fork。
            // 旧检查点未记录亲和时，已有 fork 标签表示当前线程已完成分叉。
            let explicit_fork = input.explicit_fork
                && self.transport_affinity != input.transport_affinity
                && (self.transport_affinity.is_some() || self.fork.is_none());
            self.transport_affinity
                .clone_from(&input.transport_affinity);
            if (explicit_fork || input.branched) && !already_rotated && self.current.is_some() {
                let (trajectory, cascade) = next_ids();
                if explicit_fork {
                    session_event = Some("event=upstream_session action=rotate reason=branched");
                    // Never substitute a client conversation ID for a missing legacy upstream ID.
                    self.fork = self.upstream_cascade_id.map(|source| Fork {
                        fork_source_cascade_id: source,
                        fork_boundary_step_index: self.step.to_string(),
                    });
                    self.upstream_cascade_id = Some(cascade);
                } else {
                    // 本地 rewind 只换轨迹，不把旧分叉标签带入新轨迹。
                    self.fork = None;
                }
                self.trajectory_id = trajectory;
                self.rotated_admission_id = input.admission_id.clone();
                if self.logical_turn_id != input.logical {
                    self.pending_tools.clear();
                }
            }
            let gap = input.provider_changed.is_none()
                && self
                    .current
                    .as_ref()
                    .is_some_and(|g| g.host_index.checked_add(1) != Some(input.host_index));
            if gap {
                self.pending_tools.clear();
                self.used_claude_conservative = true;
                self.used_non_gemini_model = true;
            }
            if let Some(previous) = &self.current
                && !previous.finished
            {
                self.step = self.step.max(previous.input_step.saturating_add(1));
                self.pending_tools.clear();
            }
            let window_changed = self.window_id != input.window;
            if window_changed {
                self.window_id = input.window.clone();
            }
            if self.logical_turn_id != input.logical {
                let previous = std::mem::replace(&mut self.logical_turn_id, input.logical.clone());
                self.last_execution_id = if gap { None } else { Some(previous) };
                self.step = self.step.saturating_add(1);
                if window_changed {
                    self.pending_tools.clear();
                }
            }
            // Each outstanding emitted call can consume at most one new matching result.
            // Even when `window_id` changed due to per-turn request control updates (e.g.
            // `tool_choice` changing between tool-call and tool-result), consume any newly
            // delivered results for the active logical turn before discarding stale entries.
            let tool_history_dropped = self.pending_tools.iter().any(|pending| {
                input.result_counts.get(&pending.id).copied().unwrap_or(0) < pending.history_results
            });
            if tool_history_dropped {
                self.pending_tools.clear();
            } else {
                for pending in &mut self.pending_tools {
                    let count = input.result_counts.get(&pending.id).copied().unwrap_or(0);
                    if count > pending.prior_results {
                        self.step = self.step.saturating_add(1);
                        pending.prior_results = usize::MAX;
                    }
                }
                self.pending_tools.retain(|p| p.prior_results != usize::MAX);
                if window_changed {
                    self.pending_tools.clear();
                }
            }
            let ordinal = self.generations;
            self.generations = self.generations.saturating_add(1);
            self.current = Some(Generation {
                id: input.turn.clone(),
                host_index: input.host_index,
                ordinal,
                input_step: self.step,
                finished: false,
                claude: Some(input.claude),
            });
        }
        if retry {
            let current = self.current.as_mut().expect("generation exists");
            // 已结算的上游尝试占一步；仅重复预留（含 CAS 重算）不增加步数。
            if current.finished {
                current.input_step = self.step;
            }
            current.finished = false;
            current.claude = Some(input.claude);
        }
        self.used_claude |= input.claude;
        self.used_claude_conservative |= input.claude || !input.api_known || legacy_mixed;
        self.used_non_gemini_model |= !input.google || legacy_mixed;
        let generation = self.current.as_ref().expect("generation exists");
        Ok(Labels {
            session_event,
            request_id: format!("{}-{}", self.trajectory_id, generation.ordinal),
            cascade_id: self.effective_upstream_cascade_id(),
            fork: self.fork.clone(),
            trajectory_id: self.trajectory_id,
            last_step_index: generation.input_step,
            last_execution_id: self.last_execution_id.clone(),
            used_claude: self.used_claude,
            used_claude_conservative: self.used_claude_conservative,
            used_non_gemini_model: self.used_non_gemini_model,
            signed_turns: self.signed_turns.clone(),
        })
    }
    fn finish(
        &mut self,
        turn: &str,
        result_counts: &std::collections::BTreeMap<String, usize>,
        response: Option<&AiResponse>,
    ) -> Result<(), PluginError> {
        let generation = self
            .current
            .as_mut()
            .filter(|g| g.id == turn)
            .ok_or_else(|| {
                crate::wire::invalid("Antigravity lifecycle generation changed during inference")
            })?;
        self.step = generation.input_step.saturating_add(1);
        generation.finished = true;
        let origin_claude = generation.claude;
        self.pending_tools.retain(|p| p.generation != turn);
        if let Some(response) = response {
            // Keep occurrence offsets only for emitted IDs, not the full input history.
            let mut baselines = std::collections::BTreeMap::<String, usize>::new();
            let mut record = |id: &str| {
                let history_results = result_counts.get(id).copied().unwrap_or(0);
                let baseline = baselines.entry(id.to_owned()).or_insert(history_results);
                self.pending_tools.push(PendingTool {
                    id: id.to_owned(),
                    prior_results: *baseline,
                    history_results,
                    generation: turn.to_owned(),
                });
                *baseline += 1;
            };
            for item in &response.items {
                if item.role != Role::Assistant {
                    continue;
                }
                if let Some(calls) = &item.tool_calls {
                    for call in calls {
                        record(call.id.as_str());
                    }
                }
                if let MessageContent::Blocks(blocks) = &item.content {
                    for block in blocks {
                        if let ContentBlock::ToolUse { id, .. }
                        | ContentBlock::ServerToolUse { id, .. } = block
                        {
                            // Canonical items may expose the same call in both forms.
                            if !item
                                .tool_calls
                                .as_ref()
                                .is_some_and(|calls| calls.iter().any(|call| call.id == *id))
                            {
                                record(id.as_str());
                            }
                        }
                    }
                }
            }
            for digest in response_signed_turn_digests(response, origin_claude) {
                self.signed_turns
                    .retain(|existing| existing.signature_hash != digest.signature_hash);
                self.signed_turns.push(digest);
            }
            if self.signed_turns.len() > MAX_SIGNED_TURNS {
                let overflow = self.signed_turns.len() - MAX_SIGNED_TURNS;
                self.signed_turns.drain(..overflow);
            }
        }
        Ok(())
    }
}

fn update<T>(
    cell: &Cell,
    mut transition: impl FnMut(Option<State>) -> Result<(State, T), PluginError>,
) -> Result<T, PluginError> {
    loop {
        let snapshot = cell.load().map_err(PluginError::from)?;
        let state = snapshot
            .payload
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| crate::wire::invalid("invalid Antigravity lifecycle state"))?;
        let (state, result) = transition(state)?;
        let bytes = serde_json::to_vec(&state)
            .map_err(|_| crate::wire::invalid("cannot encode Antigravity lifecycle state"))?;
        match cell.compare_exchange(snapshot.revision, Some(&bytes)) {
            Ok(()) => return Ok(result),
            Err(Error::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(crate) struct Reservation {
    cell: Cell,
    turn: String,
    result_counts: std::collections::BTreeMap<String, usize>,
}
impl Reservation {
    pub fn begin(input: Input) -> Result<(Self, Labels), PluginError> {
        let cell = state::open(Scope::Conversation, KEY).map_err(PluginError::from)?;
        let mut trajectory = None;
        let mut upstream_cascade = None;
        let mut rotated_ids = None;
        let labels = update(&cell, |state| {
            let mut state = state.unwrap_or_else(|| {
                let trajectory_id = *trajectory.get_or_insert_with(uuid::Uuid::new_v4);
                let upstream_cascade_id = *upstream_cascade.get_or_insert_with(|| {
                    loop {
                        let candidate = uuid::Uuid::new_v4();
                        if candidate != trajectory_id {
                            break candidate;
                        }
                    }
                });
                State::new(&input, trajectory_id, upstream_cascade_id)
            });
            let labels = state.begin_with_rotator(&input, &mut || {
                *rotated_ids.get_or_insert_with(|| (uuid::Uuid::new_v4(), uuid::Uuid::new_v4()))
            })?;
            Ok((state, labels))
        })?;
        Ok((
            Self {
                cell,
                turn: input.turn,
                result_counts: input.result_counts,
            },
            labels,
        ))
    }
    pub fn finish(self, response: Option<&AiResponse>) -> Result<(), PluginError> {
        update(&self.cell, |state| {
            let mut state =
                state.ok_or_else(|| crate::wire::invalid("missing Antigravity lifecycle state"))?;
            state.finish(&self.turn, &self.result_counts, response)?;
            Ok((state, ()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_protocol_contract::protocol::ir::ToolCall;

    fn input(turn: &str, logical: &str) -> Input {
        Input {
            cascade: "cascade".into(),
            window: "window".into(),
            logical: logical.into(),
            turn: turn.into(),
            host_index: match turn {
                "a" => 0,
                "b" => 1,
                "c" => 2,
                "d" => 3,
                _ => panic!("unknown test turn"),
            },
            mixed_providers: false,
            provider_changed: None,
            branched: false,
            explicit_fork: false,
            transport_affinity: Some("parent".into()),
            admission_id: None,
            history_has_prior_turns: false,
            history_steps_hint: 0,
            result_counts: Default::default(),
            claude: false,
            api_known: true,
            google: true,
        }
    }
    impl State {
        fn begin(&mut self, input: &Input) -> Result<Labels, PluginError> {
            self.begin_with_rotator(input, &mut || (uuid::Uuid::new_v4(), uuid::Uuid::new_v4()))
        }
    }
    fn response(ids: &[&str]) -> AiResponse {
        let mut response = AiResponse::new("response", "model");
        for id in ids {
            response.push_tool_call(ToolCall::json(*id, "tool", "{}"));
        }
        response
    }
    fn done(state: &mut State, input: &Input, ids: &[&str]) {
        state
            .finish(&input.turn, &input.result_counts, Some(&response(ids)))
            .unwrap();
    }
    fn new_state(input: &Input) -> State {
        State::new(input, uuid::Uuid::nil(), uuid::Uuid::from_u128(1))
    }

    #[test]
    fn fresh_multiturn_and_retry_replace_outcome() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        let first = state.begin(&a).unwrap();
        assert_eq!(first.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(first.last_step_index, 0);
        assert!(
            !first.used_claude && !first.used_claude_conservative && !first.used_non_gemini_model
        );
        state.finish("a", &a.result_counts, None).unwrap();
        let retry = state.begin(&a).unwrap();
        assert_eq!(retry.request_id, first.request_id);
        assert_eq!(retry.last_step_index, 1);
        assert_eq!(state.begin(&a).unwrap().last_step_index, 1);
        done(&mut state, &a, &[]);
        let b = input("b", "second");
        let second = state.begin(&b).unwrap();
        assert_eq!(second.last_step_index, 3);
        assert_eq!(second.last_execution_id.as_deref(), Some("first"));
        done(&mut state, &b, &[]);
        let c = input("c", "second");
        let continuation = state.begin(&c).unwrap();
        assert_eq!(continuation.last_step_index, 4);
        assert_eq!(continuation.last_execution_id.as_deref(), Some("first"));
    }

    #[test]
    fn superseded_turn_cannot_replace_newer_generation() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &[]);

        let mut b = input("b", "first");
        b.claude = true;
        b.google = false;
        state.begin(&b).unwrap();
        done(&mut state, &b, &[]);

        let error = match state.begin(&a) {
            Err(error) => error,
            Ok(_) => panic!("superseded turn was accepted"),
        };
        assert!(matches!(
            error.kind,
            stravia_vendor_sdk::ErrorKind::Cancelled
        ));
        let mut same_index = input("a", "first");
        same_index.host_index = b.host_index;
        assert!(matches!(
            state.begin(&same_index),
            Err(PluginError {
                kind: stravia_vendor_sdk::ErrorKind::Cancelled,
                ..
            })
        ));

        let c = input("c", "first");
        let labels = state.begin(&c).unwrap();
        assert_eq!(labels.request_id, format!("{}-2", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 2);
        assert!(
            labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
    }

    #[test]
    fn failure_counts_once_without_assistant_history() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        state.finish("a", &a.result_counts, None).unwrap();
        let b = input("b", "first");
        let labels = state.begin(&b).unwrap();
        assert_eq!(labels.request_id, format!("{}-1", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 1);
    }

    #[test]
    fn emitted_results_replays_and_reused_id() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &["x", "y"]);
        let mut b = input("b", "first");
        b.result_counts.insert("x".into(), 1);
        b.result_counts.insert("y".into(), 1);
        assert_eq!(state.begin(&b).unwrap().last_step_index, 3);
        done(&mut state, &b, &["x"]);
        let mut c = input("c", "first");
        c.result_counts = b.result_counts.clone();
        assert_eq!(state.begin(&c).unwrap().last_step_index, 4);
        done(&mut state, &c, &[]);
        let mut d = input("d", "first");
        d.result_counts = b.result_counts.clone();
        d.result_counts.insert("x".into(), 2);
        assert_eq!(state.begin(&d).unwrap().last_step_index, 6);
    }

    #[test]
    fn duplicated_canonical_call_representation_counts_once() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        let mut combined = AiResponse::new("response", "model");
        combined.items.push(response(&["x"]).to_assistant_item());
        state
            .finish(&a.turn, &a.result_counts, Some(&combined))
            .unwrap();
        assert_eq!(state.pending_tools.len(), 1);
        let mut b = input("b", "first");
        b.result_counts.insert("x".into(), 1);
        assert_eq!(state.begin(&b).unwrap().last_step_index, 2);
    }

    #[test]
    fn canonical_item_collects_each_result() {
        use stravia_protocol_codec::transform::ProtocolTransform;
        use stravia_protocol_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
        let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
        let mut request = ProtocolTransform::global()
            .bind(protocol, protocol)
            .unwrap()
            .decode_request(
                serde_json::json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
            )
            .unwrap();
        request.items[0].content = serde_json::from_value(serde_json::json!([
            {"type":"tool_result","tool_use_id":"x","content":"one"},
            {"type":"tool_result","tool_use_id":"y","content":"two"}
        ]))
        .unwrap();
        let mut provider: ProviderSnapshot = serde_json::from_value(serde_json::json!({
            "provider_id":"antigravity", "channel":"oauth", "base_url":crate::BASE_URL,
            "protocol":"google-gemini", "operation_metadata":{
                "client_conversation_id":"root", "context_window_id":"window", "logical_turn_id":"logical",
                "model_turn_id":"turn", "model_turn_index":0, "model_turn_mixed_providers":false, "context_window_index":0, "user_prompt_index":1
            }
        })).unwrap();
        let input = Input::new(&provider, &request, None, Some(&serde_json::json!(4))).unwrap();
        assert_eq!(input.result_counts.get("x"), Some(&1));
        assert_eq!(input.result_counts.get("y"), Some(&1));
        request.items[0].content = MessageContent::Text("hello".to_owned().into());
        provider.operation_metadata.remove("user_prompt_index");
        provider.operation_metadata.remove("context_window_index");
        let input = Input::new(&provider, &request, None, Some(&serde_json::json!(4))).unwrap();
        let mut state = new_state(&input);
        let labels = state.begin(&input).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 0);
        assert!(
            !labels.used_claude && labels.used_claude_conservative && !labels.used_non_gemini_model
        );
    }

    #[test]
    fn imported_and_prefix_rewritten_history_starts_clean_trajectory_without_fallback() {
        use serde_json::json;
        use stravia_protocol_codec::transform::ProtocolTransform;
        use stravia_protocol_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;

        let request = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .unwrap()
            .decode_request(json!({
                "model": "test-route",
                "input": [
                    {"role":"developer","content":"Answer briefly."},
                    {"role":"user","content":"First context."},
                    {"role":"assistant","content":"Prior answer."},
                    {"role":"user","content":"Follow-up prompt."}
                ]
            }))
            .unwrap();
        let provider: ProviderSnapshot = serde_json::from_value(json!({
            "provider_id":"antigravity", "channel":"oauth", "base_url":crate::BASE_URL,
            "protocol":"google-gemini", "operation_metadata":{
                "client_conversation_id":"root", "context_window_id":"window",
                "logical_turn_id":"logical", "model_turn_id":"turn",
                "model_turn_index":0, "model_turn_mixed_providers":false
            }
        }))
        .unwrap();

        let input = Input::new(&provider, &request, Some(&json!(1)), Some(&json!(4))).unwrap();
        let labels = new_state(&input).begin(&input).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 2);
        assert!(
            !labels.used_claude
                && !labels.used_claude_conservative
                && !labels.used_non_gemini_model
        );

        let mut mixed_provider = provider.clone();
        mixed_provider
            .operation_metadata
            .insert("model_turn_mixed_providers".into(), json!(true));
        let mixed =
            Input::new(&mixed_provider, &request, Some(&json!(1)), Some(&json!(4))).unwrap();
        let labels = new_state(&mixed).begin(&mixed).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 2);
        assert!(
            !labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
    }

    #[test]
    fn host_cursor_gaps_and_mixed_provider_retries_keep_monotonic_counters() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        let mut skipped = input("b", "second");
        skipped.host_index = 2;
        let labels = state.begin(&skipped).unwrap();
        assert_eq!(labels.request_id, format!("{}-1", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 2);
        assert!(labels.last_execution_id.is_none());
        assert!(
            !labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
        done(&mut state, &skipped, &[]);
        let mut following = input("c", "third");
        following.host_index = 3;
        let labels = state.begin(&following).unwrap();
        assert_eq!(labels.request_id, format!("{}-2", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 4);
        assert_eq!(labels.last_execution_id.as_deref(), Some("second"));

        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &["pending"]);
        let mut mixed_retry = input("a", "first");
        mixed_retry.mixed_providers = true;
        let labels = state.begin(&mixed_retry).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 1);
        assert!(state.pending_tools.is_empty());
        assert!(
            !labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
        mixed_retry.host_index = 1;
        assert!(state.begin(&mixed_retry).is_err());

        let mut imported = input("a", "first");
        imported.host_index = 7;
        let mut state = new_state(&imported);
        let labels = state.begin(&imported).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 0);
        assert!(
            !labels.used_claude
                && !labels.used_claude_conservative
                && !labels.used_non_gemini_model
        );
    }

    #[test]
    fn legacy_mixed_provider_history_clears_pending_tools_without_dropping_counters() {
        let mut first_mixed = input("a", "first");
        first_mixed.mixed_providers = true;
        let mut state = new_state(&first_mixed);
        let labels = state.begin(&first_mixed).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 0);
        assert!(labels.used_claude_conservative && labels.used_non_gemini_model);

        let mut a = input("a", "first");
        a.claude = true;
        a.google = false;
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        state.finish(&a.turn, &a.result_counts, None).unwrap();
        let mut b = input("b", "second");
        b.mixed_providers = true;
        let labels = state.begin(&b).unwrap();
        assert_eq!(labels.request_id, format!("{}-1", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 2);
        assert_eq!(labels.last_execution_id.as_deref(), Some("first"));
        assert!(
            labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
        done(&mut state, &b, &["kept"]);
        assert_eq!(state.pending_tools.len(), 1);
        let mut c = input("c", "second");
        c.mixed_providers = true;
        let labels = state.begin(&c).unwrap();
        assert_eq!(labels.request_id, format!("{}-2", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 3);
        assert!(state.pending_tools.is_empty());
        assert_eq!(labels.last_execution_id.as_deref(), Some("first"));
        assert!(
            labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
    }

    #[test]
    fn provider_change_resets_once_even_at_a_fork_and_preserves_new_tool_steps() {
        let mut a = input("a", "first");
        a.claude = true;
        a.google = false;
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        let mut b = input("b", "second");
        b.branched = true;
        b.explicit_fork = true;
        b.transport_affinity = Some("child".into());
        b.admission_id = Some("old".into());
        let old = state.begin(&b).unwrap();
        assert!(old.fork.is_some() && old.last_execution_id.is_some());
        done(&mut state, &b, &["old-tool"]);

        let mut c = input("c", "second");
        c.branched = true;
        c.explicit_fork = true;
        c.admission_id = Some("new".into());
        c.mixed_providers = true;
        c.provider_changed = Some(true);
        c.result_counts.insert("old-tool".into(), 1);
        let changed = state.begin(&c).unwrap();
        assert_eq!(
            changed.session_event,
            Some("event=upstream_session action=rotate reason=provider_changed")
        );
        assert_ne!(changed.cascade_id, old.cascade_id);
        assert_ne!(changed.trajectory_id, old.trajectory_id);
        assert!(changed.last_execution_id.is_none() && changed.fork.is_none());
        assert_eq!(changed.last_step_index, 0);
        assert!(
            !changed.used_claude
                && !changed.used_claude_conservative
                && !changed.used_non_gemini_model
        );
        state.finish(&c.turn, &c.result_counts, None).unwrap();
        let retry = state.begin(&c).unwrap();
        assert_eq!(retry.request_id, changed.request_id);
        assert_eq!(retry.cascade_id, changed.cascade_id);
        assert_eq!(retry.last_step_index, 1);
        done(&mut state, &c, &["x", "y"]);
        b.provider_changed = Some(true);
        assert!(state.begin(&b).is_err());
        let mut d = input("d", "second");
        d.mixed_providers = true;
        d.provider_changed = Some(false);
        d.host_index += 1;
        d.result_counts.insert("x".into(), 1);
        d.result_counts.insert("y".into(), 1);
        let next = state.begin(&d).unwrap();
        assert_eq!(next.request_id, format!("{}-1", changed.trajectory_id));
        assert_eq!(next.last_step_index, 4);
        assert!(!next.used_claude_conservative && !next.used_non_gemini_model);
    }

    #[test]
    fn interrupted_window_change_and_legacy_null_state_stay_monotonic() {
        let mut first = input("a", "first");
        first.claude = true;
        first.google = false;
        let mut state = new_state(&first);
        state.begin(&first).unwrap();
        done(&mut state, &first, &[]);
        let next = input("b", "first");
        let labels = state.begin(&next).unwrap();
        assert!(
            labels.used_claude && labels.used_claude_conservative && labels.used_non_gemini_model
        );
        assert_eq!(labels.last_step_index, 1);
        // Simulate interrupted generation `b` (never finished) followed by logical turn `second`.
        let after_interruption = input("c", "second");
        let labels = state.begin(&after_interruption).unwrap();
        assert_eq!(labels.request_id, format!("{}-2", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 3);
        assert_eq!(labels.last_execution_id.as_deref(), Some("first"));

        let mut first = input("a", "first");
        first.google = false;
        let mut state = new_state(&first);
        state.begin(&first).unwrap();
        done(&mut state, &first, &["stale"]);
        let mut next = input("b", "first");
        next.window = "replacement".into();
        let labels = state.begin(&next).unwrap();
        assert!(
            !labels.used_claude && !labels.used_claude_conservative && labels.used_non_gemini_model
        );
        assert_eq!(labels.last_step_index, 1);
        assert_eq!(labels.request_id, format!("{}-1", uuid::Uuid::nil()));
        assert!(state.pending_tools.is_empty());

        // Legacy v1 persisted state with null counters deserializes cleanly and advances monotonically.
        let legacy: State = serde_json::from_value(serde_json::json!({
            "version": 1,
            "trajectory_id": uuid::Uuid::nil(),
            "cascade_id": "cascade",
            "window_id": "window",
            "logical_turn_id": "first",
            "last_execution_id": null,
            "generations": null,
            "step": null,
            "used_claude": false,
            "used_claude_conservative": true,
            "used_non_gemini_model": true,
            "current": {
                "id": "a",
                "host_index": 0,
                "ordinal": null,
                "input_step": null,
                "finished": true
            },
            "pending_tools": []
        }))
        .unwrap();
        let mut state = legacy;
        let b = input("b", "second");
        let labels = state.begin(&b).unwrap();
        assert_eq!(labels.request_id, format!("{}-0", uuid::Uuid::nil()));
        assert_eq!(labels.last_step_index, 1);
    }

    #[test]
    fn legacy_session_diagnostic_contains_no_identifiers() {
        let mut a = input("a", "first");
        a.cascade = uuid::Uuid::new_v4().to_string();
        let mut state = new_state(&a);
        state.upstream_cascade_id = None;
        let labels = state.begin(&a).unwrap();
        assert_eq!(
            labels.session_event,
            Some("event=upstream_session action=fallback reason=legacy_missing_id")
        );
        assert_eq!(labels.cascade_id, a.cascade);
    }

    #[test]
    fn rewind_rotates_only_trajectory_once_and_continues_the_signed_checkpoint() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        let first = state.begin(&a).unwrap();
        let mut answer = response(&[]);
        answer.push_reasoning("plan", Some("gemini-sig".into()));
        state
            .finish(&a.turn, &a.result_counts, Some(&answer))
            .unwrap();

        let mut b = input("b", "edited");
        b.branched = true;
        b.admission_id = Some("rewind".into());
        let edited = state.begin(&b).unwrap();
        assert_eq!(edited.cascade_id, first.cascade_id);
        assert_ne!(edited.trajectory_id, first.trajectory_id);
        assert!(edited.fork.is_none());
        assert_eq!(edited.request_id, format!("{}-1", edited.trajectory_id));
        assert_eq!(edited.last_step_index, 2);
        assert_eq!(edited.last_execution_id.as_deref(), Some("first"));
        assert_eq!(edited.signed_turns.len(), 1);
        assert_eq!(
            edited.signed_turns[0].signature_hash,
            sha256_bytes(b"gemini-sig")
        );
        let retry = state.begin(&b).unwrap();
        assert_eq!(retry.request_id, edited.request_id);
        assert_eq!(retry.cascade_id, first.cascade_id);
        done(&mut state, &b, &[]);

        let mut c = input("c", "next");
        c.branched = true;
        c.admission_id = b.admission_id.clone();
        let next = state.begin(&c).unwrap();
        assert_eq!(next.request_id, format!("{}-2", edited.trajectory_id));
        assert_eq!(next.cascade_id, first.cascade_id);
        assert_eq!(next.last_step_index, 4);
        assert_eq!(next.last_execution_id.as_deref(), Some("edited"));
        assert_eq!(next.signed_turns, edited.signed_turns);
        assert!(next.fork.is_none());
        done(&mut state, &c, &[]);

        let continuation = state.begin(&input("d", "follow-up")).unwrap();
        assert_eq!(continuation.cascade_id, first.cascade_id);
        assert_eq!(continuation.trajectory_id, edited.trajectory_id);
        assert!(continuation.fork.is_none());
    }

    fn child_turn(index: u64, branched: bool, source: Value) -> Input {
        let provider: ProviderSnapshot = serde_json::from_value(serde_json::json!({
            "provider_id":"antigravity", "channel":"oauth", "base_url":crate::BASE_URL,
            "protocol":"google-gemini", "operation_metadata":{
                "client_conversation_id":"cascade", "context_window_id":"window", "logical_turn_id":format!("logical-{index}"),
                "model_turn_id":format!("turn-{index}"), "model_turn_index":index, "model_turn_mixed_providers":false,
                "atomic_admission_id":format!("admission-{index}"), "atomic_lineage_branched":branched,
                "transport_affinity":"child", "forked_from_thread_transport_affinity":source
            }
        })).unwrap();
        Input::new(&provider, &AiRequest::new("model", vec![]), None, None).unwrap()
    }

    #[test]
    fn first_fork_requires_a_nonempty_source() {
        for source in [Value::Null, false.into(), "".into()] {
            assert!(!child_turn(1, false, source).explicit_fork);
        }
    }

    #[test]
    fn first_fork_rotates_both_ids_without_prior_sibling() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        let first = state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        let child = state.begin(&child_turn(1, false, "parent".into())).unwrap();
        assert_ne!(child.trajectory_id, first.trajectory_id);
        assert_ne!(child.cascade_id, first.cascade_id);
        assert_eq!(
            child.fork.unwrap().fork_source_cascade_id.to_string(),
            first.cascade_id
        );
    }

    #[test]
    fn legacy_fork_continues_without_rotating_or_replacing_labels() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        let b = child_turn(1, false, "parent".into());
        let child = state.begin(&b).unwrap();
        let fork = child.fork.unwrap();
        done(&mut state, &b, &[]);

        let mut legacy = serde_json::to_value(state).unwrap();
        legacy.as_object_mut().unwrap().remove("transport_affinity");
        let mut state: State = serde_json::from_value(legacy).unwrap();
        let next = state.begin(&child_turn(2, false, "parent".into())).unwrap();
        assert_eq!(next.cascade_id, child.cascade_id);
        assert_eq!(next.trajectory_id, child.trajectory_id);
        let labels = next.fork.unwrap();
        assert_eq!(labels.fork_source_cascade_id, fork.fork_source_cascade_id);
        assert_eq!(
            labels.fork_boundary_step_index,
            fork.fork_boundary_step_index
        );
    }

    #[test]
    fn sticky_fork_source_rewinds_only_child_trajectory() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        let b = child_turn(1, true, "parent".into());
        let child = state.begin(&b).unwrap();
        assert!(child.fork.is_some());
        let mut answer = response(&[]);
        answer.push_reasoning("plan", Some("gemini-sig".into()));
        state
            .finish(&b.turn, &b.result_counts, Some(&answer))
            .unwrap();
        let mut state: State =
            serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let edited = state.begin(&child_turn(2, true, "parent".into())).unwrap();
        assert_ne!(edited.trajectory_id, child.trajectory_id);
        assert_eq!(edited.cascade_id, child.cascade_id);
        assert!(edited.fork.is_none());
        assert_eq!(edited.last_execution_id.as_deref(), Some("logical-1"));
        assert_eq!(
            edited.signed_turns[0].signature_hash,
            sha256_bytes(b"gemini-sig")
        );
    }

    #[test]
    fn checkpoint_fork_rotates_trajectory_and_cascade_once_and_inherits_counters() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        let first = state.begin(&a).unwrap();
        done(&mut state, &a, &[]);
        assert_eq!(
            first.session_event,
            Some("event=upstream_session action=create reason=first_session")
        );
        assert_eq!(first.trajectory_id, uuid::Uuid::nil());
        assert_eq!(first.request_id, format!("{}-0", uuid::Uuid::nil()));

        // ACP session/fork 显式指定来源线程。
        let mut rewind = input("b", "second-alt");
        rewind.explicit_fork = true;
        rewind.transport_affinity = Some("child".into());
        rewind.branched = true;
        rewind.admission_id = Some("adm-branch-1".into());
        let rotated_1 = uuid::Uuid::from_u128(0x1111_2222_3333_4444);
        let rotated_2 = uuid::Uuid::from_u128(0xaaaa_bbbb_cccc_dddd);
        let calls = std::cell::Cell::new(0usize);
        let mut rotator = || {
            let next = calls.get() + 1;
            calls.set(next);
            (rotated_1, rotated_2)
        };
        let branch_labels = state.begin_with_rotator(&rewind, &mut rotator).unwrap();
        assert_eq!(
            branch_labels.session_event,
            Some("event=upstream_session action=rotate reason=branched")
        );
        assert_ne!(branch_labels.cascade_id, first.cascade_id);
        assert_eq!(branch_labels.cascade_id, rotated_2.to_string());
        let fork = branch_labels.fork.unwrap();
        assert_eq!(fork.fork_source_cascade_id.to_string(), first.cascade_id);
        assert_eq!(fork.fork_boundary_step_index, "1");
        assert_eq!(branch_labels.trajectory_id, rotated_1);
        assert_eq!(branch_labels.request_id, format!("{rotated_1}-1"));
        assert_eq!(branch_labels.last_step_index, 2);
        assert_eq!(calls.get(), 1);

        // Retry of the same branched model turn must keep the rotated trajectory_id.
        state.finish("b", &rewind.result_counts, None).unwrap();
        let retry_labels = state.begin_with_rotator(&rewind, &mut rotator).unwrap();
        assert_eq!(retry_labels.session_event, None);
        assert_eq!(retry_labels.cascade_id, branch_labels.cascade_id);
        assert_eq!(retry_labels.trajectory_id, rotated_1);
        assert_eq!(retry_labels.request_id, format!("{rotated_1}-1"));
        assert_eq!(calls.get(), 1);

        // Fallback leg in the same admission (new model_turn_id, same admission_id) must NOT re-rotate.
        let mut fallback = input("c", "second-alt");
        fallback.branched = true;
        fallback.explicit_fork = true;
        fallback
            .transport_affinity
            .clone_from(&rewind.transport_affinity);
        fallback.admission_id = Some("adm-branch-1".into());
        let fallback_labels = state.begin_with_rotator(&fallback, &mut rotator).unwrap();
        assert_eq!(fallback_labels.cascade_id, branch_labels.cascade_id);
        assert_eq!(fallback_labels.trajectory_id, rotated_1);
        assert_eq!(fallback_labels.request_id, format!("{rotated_1}-2"));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn cold_start_multiturn_calibrates_steps_but_only_counts_the_current_model() {
        use stravia_protocol_contract::protocol::ir::{AiItem, MessageContent, Role};
        let text_item = |role: Role, text: &str| AiItem {
            role,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let mut provider = ProviderSnapshot {
            provider_id: "antigravity".into(),
            channel: "oauth".into(),
            base_url: "https://daily-cloudcode-pa.googleapis.com".into(),
            protocol: "google-gemini".into(),
            model: Some("gemini-3.5-pro".into()),
            model_metadata: None,
            credentials: Default::default(),
            options: Default::default(),
            client_headers: Vec::new(),
            operation_metadata: std::collections::BTreeMap::from([
                ("client_conversation_id".into(), serde_json::json!("c1")),
                ("context_window_id".into(), serde_json::json!("w1")),
                ("logical_turn_id".into(), serde_json::json!("l1")),
                ("model_turn_id".into(), serde_json::json!("m1")),
                ("model_turn_index".into(), serde_json::json!(0)),
                (
                    "model_turn_mixed_providers".into(),
                    serde_json::json!(false),
                ),
            ]),
        };
        let fresh_req = AiRequest::new(
            "gemini-3.5-pro",
            vec![text_item(Role::System, "sys"), text_item(Role::User, "hi")],
        );
        let fresh_input = Input::new(
            &provider,
            &fresh_req,
            Some(&serde_json::json!("API_PROVIDER_GOOGLE_GEMINI")),
            Some(&serde_json::json!("MODEL_PROVIDER_GOOGLE")),
        )
        .unwrap();
        let mut fresh_state = new_state(&fresh_input);
        let fresh_labels = fresh_state.begin(&fresh_input).unwrap();
        assert_eq!(fresh_labels.last_step_index, 0);
        assert!(!fresh_labels.used_claude_conservative);
        assert!(!fresh_labels.used_non_gemini_model);

        let multiturn_req = AiRequest::new(
            "gemini-3.5-pro",
            vec![
                text_item(Role::User, "u1"),
                AiItem::output_text("a1"),
                text_item(Role::User, "u2"),
            ],
        );
        provider
            .operation_metadata
            .insert("model_turn_id".into(), serde_json::json!("m2"));
        let multi_input = Input::new(
            &provider,
            &multiturn_req,
            Some(&serde_json::json!("API_PROVIDER_GOOGLE_GEMINI")),
            Some(&serde_json::json!("MODEL_PROVIDER_GOOGLE")),
        )
        .unwrap();
        let mut multi_state = new_state(&multi_input);
        let multi_labels = multi_state.begin(&multi_input).unwrap();
        assert_eq!(multi_labels.last_step_index, 2);
        assert!(!multi_labels.used_claude_conservative);
        assert!(!multi_labels.used_non_gemini_model);
        for (api, model, expected) in [(26, 3, (true, true, true)), (1, 1, (false, false, true))] {
            let input = Input::new(
                &provider,
                &multiturn_req,
                Some(&serde_json::json!(api)),
                Some(&serde_json::json!(model)),
            )
            .unwrap();
            let labels = new_state(&input).begin(&input).unwrap();
            assert_eq!(labels.last_step_index, 2);
            assert_eq!(
                (
                    labels.used_claude,
                    labels.used_claude_conservative,
                    labels.used_non_gemini_model
                ),
                expected
            );
        }
    }

    #[test]
    fn model_provider_anthropic_marks_claude_and_cells_isolate_upstream_cascade_id() {
        use stravia_protocol_contract::protocol::ir::{AiItem, MessageContent, Role};
        let provider = ProviderSnapshot {
            provider_id: "antigravity".into(),
            channel: "oauth".into(),
            base_url: "https://daily-cloudcode-pa.googleapis.com".into(),
            protocol: "google-gemini".into(),
            model: Some("claude-opus-5-5-high".into()),
            model_metadata: None,
            credentials: Default::default(),
            options: Default::default(),
            client_headers: Vec::new(),
            operation_metadata: std::collections::BTreeMap::from([
                (
                    "client_conversation_id".into(),
                    serde_json::json!("shared-client-conv"),
                ),
                ("context_window_id".into(), serde_json::json!("w1")),
                ("logical_turn_id".into(), serde_json::json!("l1")),
                ("model_turn_id".into(), serde_json::json!("m1")),
                ("model_turn_index".into(), serde_json::json!(0)),
                (
                    "model_turn_mixed_providers".into(),
                    serde_json::json!(false),
                ),
            ]),
        };
        let req = AiRequest::new(
            "claude-opus-5-5-high",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text(std::sync::Arc::new("hi".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        // `modelProvider` alone (e.g. AICode discovery without `apiProvider`) still detects Claude.
        for model_provider in [
            serde_json::json!(3),
            serde_json::json!("MODEL_PROVIDER_ANTHROPIC"),
        ] {
            let input = Input::new(&provider, &req, None, Some(&model_provider)).unwrap();
            assert!(input.claude);
            let mut state = State::new(
                &input,
                uuid::Uuid::from_u128(0x10),
                uuid::Uuid::from_u128(0x20),
            );
            let labels = state.begin(&input).unwrap();
            assert!(labels.used_claude);
            assert!(labels.used_claude_conservative);
            assert!(labels.used_non_gemini_model);
            assert_eq!(labels.cascade_id, uuid::Uuid::from_u128(0x20).to_string());
        }
        // Two independent cells for the same client_conversation_id (cross-account failover)
        // emit distinct upstream cascade IDs.
        let inp = Input::new(
            &provider,
            &req,
            Some(&serde_json::json!(24)),
            Some(&serde_json::json!(4)),
        )
        .unwrap();
        let mut acct_a = State::new(&inp, uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(0xA));
        let mut acct_b = State::new(&inp, uuid::Uuid::from_u128(2), uuid::Uuid::from_u128(0xB));
        let labels_a = acct_a.begin(&inp).unwrap();
        let labels_b = acct_b.begin(&inp).unwrap();
        assert_ne!(labels_a.cascade_id, labels_b.cascade_id);
        assert_ne!(labels_a.cascade_id, "shared-client-conv");
        assert_ne!(labels_b.cascade_id, "shared-client-conv");
    }

    #[test]
    fn tool_continuation_across_control_window_change_counts_tool_step_and_records_origin_claude() {
        let a = input("a", "first");
        let mut state = new_state(&a);
        assert_eq!(state.begin(&a).unwrap().last_step_index, 0);
        done(&mut state, &a, &[]);

        // Turn 2 emits a tool call (e.g. with tool_choice="required" -> window "w-req").
        let mut b = input("b", "second");
        b.window = "w-req".into();
        let b_labels = state.begin(&b).unwrap();
        assert_eq!(b_labels.last_step_index, 2);
        let mut fc_resp = response(&["call_1"]);
        fc_resp
            .items
            .push(stravia_protocol_contract::protocol::ir::AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                    thinking: "plan".into(),
                    signature: Some("gemini-sig".into()),
                }]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            });
        state
            .finish(&b.turn, &b.result_counts, Some(&fc_resp))
            .unwrap();
        assert_eq!(state.signed_turns.len(), 1);
        assert_eq!(state.signed_turns[0].origin_claude, Some(false));

        // Tool-result continuation changes controls (e.g. drops tool_choice -> window "w-auto")
        // within the same logical turn: matching call_1 MUST still count +1 (step 4 -> reqId /5),
        // matching official agy 1.5.21 [A-4]/[B-4], while stale pending tools are still cleared.
        let mut c = input("c", "second");
        c.window = "w-auto".into();
        c.result_counts.insert("call_1".into(), 1);
        let c_labels = state.begin(&c).unwrap();
        assert_eq!(c_labels.last_step_index, 4);
        assert!(state.pending_tools.is_empty());

        // Claude turn tags origin_claude = Some(true).
        let mut d = input("d", "third");
        d.window = "w-auto".into();
        d.claude = true;
        d.google = false;
        state.begin(&d).unwrap();
        let mut claude_resp = AiResponse::new("r", "claude-opus-5-5-high");
        claude_resp
            .items
            .push(stravia_protocol_contract::protocol::ir::AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                    thinking: "claude-thought".into(),
                    signature: Some("claude-sig".into()),
                }]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            });
        state
            .finish(&d.turn, &d.result_counts, Some(&claude_resp))
            .unwrap();
        let claude_digest = state
            .signed_turns
            .iter()
            .find(|t| t.signature_hash == sha256_bytes(b"claude-sig"))
            .unwrap();
        assert_eq!(claude_digest.origin_claude, Some(true));
    }
}
