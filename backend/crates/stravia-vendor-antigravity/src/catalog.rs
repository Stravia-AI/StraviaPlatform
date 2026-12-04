use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::{
    DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
};

use crate::selector::{self, SelectorTable, Variant};

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<DiscoverResponse, PluginError> {
    let backend = crate::aicode::ApiBackend::from_provider(provider)?;
    if backend == crate::aicode::ApiBackend::Aicode {
        let payload = crate::aicode::fetch_config(host, provider).map_err(|failure| {
            if failure
                .status
                .is_some_and(|status| crate::aicode::is_insufficient_scope(status, &failure.body))
            {
                crate::aicode::record_scope_cooldown(chrono::Utc::now().timestamp_millis());
                return plugin_error(
                    ErrorKind::Auth,
                    "Antigravity AICode requires the auth/aicode OAuth scope; re-authorize the account",
                );
            }
            failure.error
        })?;
        // 同步预热 userTier，失败不阻断目录发现。
        let _ = crate::aicode::fetch_licenses(host, provider);
        return crate::aicode::discover_from_config(&payload).ok_or_else(|| {
            plugin_error(
                ErrorKind::upstream_unknown(),
                "Upstream AICode catalog has an unsupported shape",
            )
        });
    }
    let project = crate::client::project(host, provider)?;
    let payload = crate::client::post_json(
        host,
        provider,
        "fetchAvailableModels",
        &json!({"project": project}),
    )?;
    let response = parse(&payload).ok_or_else(|| {
        plugin_error(
            ErrorKind::upstream_unknown(),
            "Upstream model catalog has an unsupported shape",
        )
    })?;
    if backend == crate::aicode::ApiBackend::Auto {
        crate::aicode::refresh_config_best_effort(host, provider);
    }
    Ok(response)
}

fn parse(payload: &Value) -> Option<DiscoverResponse> {
    let entries = payload.get("models")?.as_object()?;
    let images = match payload.get("imageGenerationModelIds") {
        Some(value) => value.as_array()?.as_slice(),
        None => &[],
    };
    let searches = match payload.get("webSearchModelIds") {
        Some(value) => value.as_array()?.as_slice(),
        None => &[],
    };
    let sorts = match payload.get("agentModelSorts") {
        Some(value) => value.as_array()?.as_slice(),
        None if payload.get("imageGenerationModelIds").is_some()
            || payload.get("webSearchModelIds").is_some() =>
        {
            &[]
        }
        None => return None,
    };
    let reroutes = match payload.get("deprecatedModelIds") {
        Some(value) => Some(value.as_object()?),
        None => None,
    };
    let shared_experiments = payload
        .get("sharedModelExperiments")
        .and_then(Value::as_object);
    let default = match payload.get("defaultAgentModelId") {
        Some(value) => Some(resolve_reroute(value.as_str()?, reroutes)?),
        None => None,
    };
    let mut seen = BTreeSet::new();
    let mut families: BTreeMap<String, Vec<Variant>> = BTreeMap::new();
    for sort in sorts {
        for group in sort.get("groups")?.as_array()? {
            for id in group.get("modelIds")?.as_array()? {
                let id = resolve_reroute(id.as_str()?, reroutes)?;
                if id.trim().is_empty() {
                    return None;
                }
                if !seen.insert(id) {
                    continue;
                }
                let Some(entry) = entries.get(id) else {
                    continue;
                };
                let details = entry.as_object()?;
                if details.get("disabled").and_then(Value::as_bool) == Some(true)
                    || is_orchestrator_entry(id, Some(details), shared_experiments)
                {
                    continue;
                }
                let metadata = model_metadata(details, shared_experiments)?;
                let slug = selector::user_facing_slug(id);
                let (family, effort) = selector::family_and_effort(slug);
                families.entry(family.into()).or_default().push(Variant {
                    id: id.into(),
                    model_enum: details
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                    slug: slug.into(),
                    effort: effort.map(str::to_owned),
                    metadata,
                });
            }
        }
    }
    let mut models = Vec::with_capacity(families.len());
    for (family, variants) in families {
        // CLI DefaultEffortForBase：同家族目录默认优先，否则选 medium，再回退首档。
        let selected = default
            .and_then(|id| variants.iter().find(|variant| variant.id == id))
            .or_else(|| {
                variants
                    .iter()
                    .find(|variant| variant.effort.as_deref() == Some("medium"))
            })
            .unwrap_or(&variants[0]);
        let selected_id = selected.id.clone();
        let mut metadata = selected.metadata.clone();
        let details = entries.get(&selected_id)?.as_object()?;
        let name = match details.get("displayName") {
            Some(value) => value.as_str()?.trim(),
            None => &family,
        };
        let name = if name.is_empty() { &family } else { name };
        let name = if let Some(effort) = selected.effort.as_deref()
            && let Some((base, label)) = name.rsplit_once(" (")
            && label
                .strip_suffix(')')
                .is_some_and(|label| label.eq_ignore_ascii_case(effort))
        {
            base
        } else {
            name
        };
        let efforts: Vec<&str> = selector::EFFORTS
            .iter()
            .copied()
            .filter(|effort| {
                variants
                    .iter()
                    .any(|variant| variant.effort.as_deref() == Some(effort))
            })
            .collect();
        metadata.insert("reasoning_efforts".into(), json!(efforts));
        // 合并规格只承诺每档都支持的输入和上下文，原始每档规格保留在选择表。
        let context = variants.iter().try_fold(i64::MAX, |min, variant| {
            variant
                .metadata
                .get("limit")?
                .get("context")?
                .as_i64()
                .map(|value| min.min(value))
        });
        if let Some(context) = context {
            metadata.insert("limit".into(), json!({"context": context}));
        } else {
            metadata.remove("limit");
        }
        let input: Vec<&str> = ["text", "image", "video", "pdf"]
            .into_iter()
            .filter(|modality| {
                variants.iter().all(|variant| {
                    variant.metadata["modalities"]["input"]
                        .as_array()
                        .is_some_and(|values| {
                            values.iter().any(|value| value.as_str() == Some(modality))
                        })
                })
            })
            .collect();
        metadata.insert(
            "modalities".into(),
            json!({"input": input, "output": ["text"]}),
        );
        metadata.insert(
            selector::EXTENSION_KEY.into(),
            serde_json::to_value(SelectorTable {
                default: selected_id.clone(),
                variants,
            })
            .ok()?,
        );
        models.push(DiscoveredModel {
            id: family.clone(),
            display_name: name.into(),
            family: Some(family),
            selector: Some(selected_id),
            capabilities: vec!["infer".into()],
            metadata,
        });
    }
    let mut seen_images = BTreeSet::new();
    for image in images {
        let id = image.as_str()?;
        if id.trim().is_empty() {
            continue;
        }
        let id = resolve_reroute(id, reroutes)?;
        if id.trim().is_empty() || !seen_images.insert(id) {
            continue;
        }
        let details = match entries.get(id) {
            Some(value) => Some(value.as_object()?),
            None => None,
        };
        if details
            .and_then(|details| details.get("disabled"))
            .and_then(Value::as_bool)
            == Some(true)
            || is_orchestrator_entry(id, details, shared_experiments)
        {
            continue;
        }
        let mut metadata = match details {
            Some(details) => model_metadata(details, shared_experiments)?,
            None => BTreeMap::from([(
                "modalities".into(),
                json!({"input": ["text"], "output": ["text"]}),
            )]),
        };
        // 仅相同公开身份合并能力；图片 effort ID 独立登记，推理保留原选择表。
        if let Some(model) = models.iter_mut().find(|model| model.id == id) {
            model.selector = Some(id.into());
            model.capabilities.push("media_image".into());
            model.metadata.get_mut("modalities")?["output"] = json!(["text", "image"]);
            continue;
        }
        metadata.get_mut("modalities")?["output"] = json!(["image"]);
        let name = match details.and_then(|details| details.get("displayName")) {
            Some(value) => value.as_str()?.trim(),
            None => id,
        };
        models.push(DiscoveredModel {
            id: id.into(),
            display_name: if name.is_empty() { id } else { name }.into(),
            family: Some(id.into()),
            selector: Some(id.into()),
            capabilities: vec!["media_image".into()],
            metadata,
        });
    }
    let mut seen_searches = BTreeSet::new();
    for search in searches {
        let id = search.as_str()?;
        if id.trim().is_empty() {
            continue;
        }
        let id = resolve_reroute(id, reroutes)?;
        if id.trim().is_empty() || !seen_searches.insert(id) {
            continue;
        }
        let details = match entries.get(id) {
            Some(value) => Some(value.as_object()?),
            None => None,
        };
        if details
            .and_then(|details| details.get("disabled"))
            .and_then(Value::as_bool)
            == Some(true)
            || is_orchestrator_entry(id, details, shared_experiments)
        {
            continue;
        }
        let mut metadata = match details {
            Some(details) => model_metadata(details, shared_experiments)?,
            None => BTreeMap::new(),
        };
        let mut search_metadata = serde_json::Map::new();
        search_metadata.insert("model_id".into(), json!(id));
        if let Some(value) = details.and_then(|details| details.get("apiProvider")) {
            search_metadata.insert("api_provider".into(), value.clone());
        }
        let search_metadata = Value::Object(search_metadata);
        // Search 是独立操作，专属身份不改变 Agent 家族的选择器或各档位。
        if let Some(model) = models.iter_mut().find(|model| model.id == id) {
            model.capabilities.push("search".into());
            model
                .metadata
                .insert("antigravity_search".into(), search_metadata);
            continue;
        }
        metadata.remove("modalities");
        metadata.insert("antigravity_search".into(), search_metadata);
        let name = match details.and_then(|details| details.get("displayName")) {
            Some(value) => value.as_str()?.trim(),
            None => id,
        };
        models.push(DiscoveredModel {
            id: id.into(),
            display_name: if name.is_empty() { id } else { name }.into(),
            family: Some(id.into()),
            selector: Some(id.into()),
            capabilities: vec!["search".into()],
            metadata,
        });
    }
    Some(DiscoverResponse {
        models,
        next_cursor: None,
    })
}

fn is_orchestrator_entry(
    id: &str,
    details: Option<&serde_json::Map<String, Value>>,
    shared_experiments: Option<&serde_json::Map<String, Value>>,
) -> bool {
    if selector::is_orchestrator_id(id) {
        return true;
    }
    let Some(details) = details else {
        return false;
    };
    if details
        .get("displayName")
        .and_then(Value::as_str)
        .is_some_and(selector::is_orchestrator_display_name)
    {
        return true;
    }
    has_plan_execute_config(details, shared_experiments)
}

fn has_plan_execute_config(
    details: &serde_json::Map<String, Value>,
    shared_experiments: Option<&serde_json::Map<String, Value>>,
) -> bool {
    if details
        .get("ignoreExperimentNames")
        .and_then(Value::as_array)
        .is_some_and(|ignored| {
            ignored
                .iter()
                .any(|name| name.as_str() == Some(selector::PLAN_EXECUTE_CONFIG_EXPERIMENT))
        })
    {
        return false;
    }
    if let Some(value) = details
        .get("modelExperiments")
        .and_then(|exps| exps.get("experiments"))
        .and_then(|map| map.get(selector::PLAN_EXECUTE_CONFIG_EXPERIMENT))
    {
        return selector::is_plan_execute_experiment(value);
    }
    let Some(shared) = shared_experiments else {
        return false;
    };
    let Some(exp_ids) = details.get("modelExperimentIds").and_then(Value::as_array) else {
        return false;
    };
    exp_ids
        .iter()
        .rev()
        .filter_map(Value::as_str)
        .find_map(|exp_id| {
            shared
                .get(exp_id)
                .and_then(|exps| exps.get("experiments"))
                .and_then(|map| map.get(selector::PLAN_EXECUTE_CONFIG_EXPERIMENT))
        })
        .is_some_and(selector::is_plan_execute_experiment)
}

fn resolve_reroute<'a>(
    mut id: &'a str,
    reroutes: Option<&'a serde_json::Map<String, Value>>,
) -> Option<&'a str> {
    let mut visited = BTreeSet::new();
    while let Some(reroute) = reroutes.and_then(|reroutes| reroutes.get(id)) {
        if !visited.insert(id) {
            return None;
        }
        id = reroute.get("newModelId")?.as_str()?;
    }
    Some(id)
}

/// Minimum output/overhead reserve subtracted from `maxTokens` when computing `agy 1.5.24`'s
/// compaction threshold (`cortex/utils/utils.GetCheckpointConfig`, `0x90be57c`).
pub(crate) const AGY_COMPACTION_MIN_RESERVE: i64 = 40_000;

/// Upper bound on `CheckpointConfig.MaxTokenLimit` for Google Vertex (`3`), Google Gemini (`24`),
/// and Anthropic Vertex (`26`) providers (`cortex/utils/utils.GetCheckpointConfig`, `0x90be642`).
pub(crate) const AGY_COMPACTION_MAX_TOKENS: i64 = 256_000;

/// Computes `agy 1.5.24`'s compaction threshold (`CheckpointConfig.MaxTokenLimit`) for a model:
/// - `reserve = max(max_output_tokens.unwrap_or(0), 40_000)`
/// - `budget = max_tokens - reserve`
/// - For Vertex/Gemini/Anthropic providers (`apiProvider` in `{3, 24, 26}` or omitted on
///   Antigravity's Vertex/Gemini/Claude fleet): `min(budget, 256_000)`.
/// - For other explicit `apiProvider` values: `budget` (`GetDefaultCheckpointConfigForModel`).
/// - When `max_tokens <= reserve` (e.g. small image models like `8192`), falls back to
///   `max_tokens` so we never advertise a zero context window.
pub(crate) fn agy_compaction_threshold(
    max_tokens: i64,
    max_output_tokens: Option<i64>,
    api_provider: Option<&Value>,
) -> i64 {
    let reserve = max_output_tokens
        .unwrap_or(0)
        .max(AGY_COMPACTION_MIN_RESERVE);
    if max_tokens <= reserve {
        return max_tokens;
    }
    let budget = max_tokens - reserve;
    if is_capped_compaction_provider(api_provider) {
        budget.min(AGY_COMPACTION_MAX_TOKENS)
    } else {
        budget
    }
}

fn is_capped_compaction_provider(api_provider: Option<&Value>) -> bool {
    match api_provider {
        None => true,
        Some(Value::Number(n)) => matches!(n.as_i64(), Some(3 | 24 | 26)),
        Some(Value::String(s)) => matches!(
            s.as_str(),
            "API_PROVIDER_GOOGLE_VERTEX"
                | "API_PROVIDER_GOOGLE_GEMINI"
                | "API_PROVIDER_ANTHROPIC_VERTEX"
        ),
        _ => false,
    }
}

/// Experiment key prefix for server-pushed `CheckpointConfig` overrides
/// (`codeium_common_pb.ExperimentKey(0xf7)` = `CASCADE_USE_EXPERIMENT_CHECKPOINTER`).
const CHECKPOINT_EXPERIMENT_KEY: &str = "CASCADE_USE_EXPERIMENT_CHECKPOINTER";
const CHECKPOINT_EXPERIMENT_PREFIX: &str = "CASCADE_USE_EXPERIMENT_CHECKPOINTER/";
const CONTEXT_WINDOW_EXPERIMENT_PREFIX: &str =
    "CASCADE_USE_EXPERIMENT_CHECKPOINTER/context-window_";
const CONTEXT_WINDOW_OPTIONS_KEY: &str = "context-window-options";

/// Resolves the effective compaction/context limit for a model, lifting `limit.context` to the
/// highest enabled server-granted checkpointer / context-window tier when present in the model's
/// merged `modelExperiments` (`CASCADE_USE_EXPERIMENT_CHECKPOINTER` and
/// `CASCADE_USE_EXPERIMENT_CHECKPOINTER/*`, plus `context-window-options` backed by a checkpointer
/// entry), clamped to the model's safe ceiling (`ClampCheckpointConfigForModelInfo`).
/// Falls back to [`agy_compaction_threshold`] when the server sends no checkpointer experiment.
pub(crate) fn resolve_compaction_context_limit(
    max_tokens: i64,
    max_output_tokens: Option<i64>,
    api_provider: Option<&Value>,
    experiments: &BTreeMap<&str, &Value>,
) -> i64 {
    if let Some(server_max) = resolve_server_max_checkpoint_limit(experiments) {
        let reserve = max_output_tokens
            .unwrap_or(0)
            .max(AGY_COMPACTION_MIN_RESERVE);
        let ceiling = if max_tokens > reserve {
            max_tokens - reserve
        } else {
            max_tokens
        };
        return server_max.min(ceiling);
    }
    agy_compaction_threshold(max_tokens, max_output_tokens, api_provider)
}

/// Merges `sharedModelExperiments` referenced by `details.modelExperimentIds`, overlays
/// `details.modelExperiments.experiments`, and removes `details.ignoreExperimentNames`
/// (exact mirror of `agy 1.5.24` `model_config.ModelExperiments`, `0x8b9a080`).
fn merge_ccpa_model_experiments<'a>(
    details: &'a serde_json::Map<String, Value>,
    shared_experiments: Option<&'a serde_json::Map<String, Value>>,
) -> BTreeMap<&'a str, &'a Value> {
    let mut merged = BTreeMap::new();
    if let Some(shared) = shared_experiments
        && let Some(ids) = details.get("modelExperimentIds").and_then(Value::as_array)
    {
        for id in ids.iter().filter_map(Value::as_str) {
            if let Some(exps) = shared
                .get(id)
                .and_then(|entry| entry.get("experiments"))
                .and_then(Value::as_object)
            {
                for (key, value) in exps {
                    merged.insert(key.as_str(), value);
                }
            }
        }
    }
    if let Some(exps) = details
        .get("modelExperiments")
        .and_then(|entry| entry.get("experiments"))
        .and_then(Value::as_object)
    {
        for (key, value) in exps {
            merged.insert(key.as_str(), value);
        }
    }
    if let Some(ignored) = details
        .get("ignoreExperimentNames")
        .and_then(Value::as_array)
    {
        for name in ignored.iter().filter_map(Value::as_str) {
            merged.remove(name);
        }
    }
    merged
}

fn experiment_string_value(value: &Value) -> Option<&str> {
    value
        .get("stringValue")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

enum CheckpointLimitParse {
    Enabled(i64),
    EnabledNoLimit,
    DisabledOrInvalid,
}

fn parse_checkpoint_override(raw: &str) -> CheckpointLimitParse {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
        return CheckpointLimitParse::DisabledOrInvalid;
    };
    if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
        return CheckpointLimitParse::DisabledOrInvalid;
    }
    let limit = obj
        .get("max_token_limit")
        .or_else(|| obj.get("maxTokenLimit"))
        .and_then(|value| match value {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .filter(|&n| n > 0);
    match limit {
        Some(n) => CheckpointLimitParse::Enabled(n),
        None => CheckpointLimitParse::EnabledNoLimit,
    }
}

/// Parses preset context-window option labels (`256K`, `512K`, `900K`, or raw token counts),
/// mirroring `backend.ContextWindow.MaxTokenLimit` (`0xa6f2d20`).
fn parse_context_window_name_tokens(name: &str) -> Option<i64> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return None;
    }
    if let Some(digits) = trimmed.strip_suffix(['K', 'k']) {
        return digits
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)
            .and_then(|n| n.checked_mul(1_000));
    }
    if let Some(digits) = trimmed.strip_suffix(['M', 'm']) {
        return digits
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)
            .and_then(|n| n.checked_mul(1_000_000));
    }
    trimmed.parse::<i64>().ok().filter(|&n| n > 0)
}

fn resolve_server_max_checkpoint_limit(experiments: &BTreeMap<&str, &Value>) -> Option<i64> {
    let mut best: Option<i64> = None;
    let mut record = |limit: i64| {
        best = Some(best.map_or(limit, |prev| prev.max(limit)));
    };
    for (&key, &value) in experiments {
        if key != CHECKPOINT_EXPERIMENT_KEY && !key.starts_with(CHECKPOINT_EXPERIMENT_PREFIX) {
            continue;
        }
        let Some(raw) = experiment_string_value(value) else {
            continue;
        };
        match parse_checkpoint_override(raw) {
            CheckpointLimitParse::Enabled(limit) => record(limit),
            CheckpointLimitParse::EnabledNoLimit => {
                if let Some(window) = key.strip_prefix(CONTEXT_WINDOW_EXPERIMENT_PREFIX)
                    && let Some(limit) = parse_context_window_name_tokens(window)
                {
                    record(limit);
                }
            }
            CheckpointLimitParse::DisabledOrInvalid => {}
        }
    }
    if let Some(raw_options) = experiments
        .get(CONTEXT_WINDOW_OPTIONS_KEY)
        .and_then(|value| experiment_string_value(value))
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw_options)
        && let Some(options) = obj.get("options").and_then(Value::as_array)
    {
        for option in options {
            let Some(name) = option
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
            else {
                continue;
            };
            let lookup = format!("{CONTEXT_WINDOW_EXPERIMENT_PREFIX}{name}");
            let Some(raw_checkpoint) = experiments
                .get(lookup.as_str())
                .and_then(|value| experiment_string_value(value))
            else {
                continue;
            };
            match parse_checkpoint_override(raw_checkpoint) {
                CheckpointLimitParse::Enabled(limit) => record(limit),
                CheckpointLimitParse::EnabledNoLimit => {
                    if let Some(limit) = parse_context_window_name_tokens(name) {
                        record(limit);
                    }
                }
                CheckpointLimitParse::DisabledOrInvalid => {}
            }
        }
    }
    best
}

fn model_metadata(
    details: &serde_json::Map<String, Value>,
    shared_experiments: Option<&serde_json::Map<String, Value>>,
) -> Option<BTreeMap<String, Value>> {
    for field in [
        "disabled",
        "isInternal",
        "supportsImages",
        "supportsVideo",
        "supportsPdf",
        "supportsThinking",
    ] {
        if details.get(field).is_some_and(|value| !value.is_boolean()) {
            return None;
        }
    }
    let mut metadata = BTreeMap::new();
    for field in ["apiProvider", "modelProvider"] {
        if let Some(value) = details.get(field) {
            metadata.insert(field.into(), value.clone());
        }
    }
    let mut input = vec!["text"];
    for (field, modality) in [
        ("supportsImages", "image"),
        ("supportsVideo", "video"),
        ("supportsPdf", "pdf"),
    ] {
        if details.get(field).and_then(Value::as_bool) == Some(true) {
            input.push(modality);
        }
    }
    metadata.insert(
        "modalities".into(),
        json!({"input": input, "output": ["text"]}),
    );
    let mut max_output_tokens = None;
    if let Some(value) = details.get("maxOutputTokens") {
        let number = value.as_i64().and_then(|value| i32::try_from(value).ok())?;
        if number < 0 {
            return None;
        }
        if number > 0 {
            max_output_tokens = Some(i64::from(number));
            metadata.insert("maxOutputTokens".into(), json!(number));
        }
    }
    if let Some(value) = details.get("maxTokens") {
        let number = value.as_i64()?;
        if number < 0 {
            return None;
        }
        if number > 0 {
            let experiments = merge_ccpa_model_experiments(details, shared_experiments);
            let compaction_context = resolve_compaction_context_limit(
                number,
                max_output_tokens,
                details.get("apiProvider"),
                &experiments,
            );
            metadata.insert("limit".into(), json!({"context": compaction_context}));
        }
    }
    // 标量预算不能证明 low/medium/high 等离散 effort，保持上游声明而不编造范围。
    if let Some(thinking) = details.get("supportsThinking") {
        metadata.insert("supportsThinking".into(), thinking.clone());
        for field in ["thinkingBudget", "minThinkingBudget", "thinkingLevel"] {
            if let Some(value) = details.get(field) {
                value.as_i64()?;
                metadata.insert(field.into(), value.clone());
            }
        }
    }
    Some(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_account_keys_and_filters_unavailable_models() {
        let result = parse(&json!({"agentModelSorts": [{"groups": [{"modelIds": ["live-account-id", "disabled"]}]}], "models": {
            "live-account-id": {"model": "MODEL_ENUM_NAME", "displayName": "Account model", "supportsImages": true, "supportsPdf": true, "supportsVideo": true, "supportsThinking": true, "thinkingBudget": 2048, "maxTokens": 131072},
            "disabled": {"disabled": true}, "internal": {"isInternal": true}
        }})).unwrap();
        assert_eq!(result.models.len(), 1);
        let model = &result.models[0];
        assert_eq!(model.id, "live-account-id");
        assert_eq!(
            model.metadata["modalities"],
            json!({"input": ["text", "image", "video", "pdf"], "output": ["text"]})
        );
        assert_eq!(model.metadata["limit"], json!({"context": 91072}));
        assert_eq!(model.metadata["supportsThinking"], true);
    }

    #[test]
    fn rejects_malformed_catalog_without_guessing_models() {
        for payload in [
            json!({}),
            json!({"models": []}),
            json!({"agentModelSorts": [{"groups": [{"modelIds": ["x"]}]}], "models": {"x": {"disabled": "false"}}}),
            json!({"agentModelSorts": [{"groups": [{"modelIds": ["x"]}]}], "models": {"x": {"maxTokens": -1}}}),
            json!({"agentModelSorts": [{"groups": [{"modelIds": [7]}]}], "models": {}}),
            json!({"imageGenerationModelIds": "image", "models": {}}),
            json!({"imageGenerationModelIds": [7], "models": {}}),
            json!({"imageGenerationModelIds": ["image"], "models": {"image": {"supportsImages": "true"}}}),
        ] {
            assert!(parse(&payload).is_none());
        }
    }

    #[test]
    fn family_default_prefers_medium_without_overriding_the_catalog_default() {
        let mut payload = json!({
            "defaultAgentModelId": "gemini-4-argon-medium",
            "agentModelSorts": [{"groups": [{"modelIds": [
                "gemini-4-hydrogen-high", "gemini-4-hydrogen-xhigh", "gemini-4-hydrogen-medium", "gemini-4-hydrogen-low"
            ]}]}],
            "models": {
                "gemini-4-hydrogen-high": {}, "gemini-4-hydrogen-xhigh": {},
                "gemini-4-hydrogen-medium": {}, "gemini-4-hydrogen-low": {}
            }
        });
        assert_eq!(
            parse(&payload).unwrap().models[0].selector.as_deref(),
            Some("gemini-4-hydrogen-medium")
        );
        payload["defaultAgentModelId"] = json!("gemini-4-hydrogen-low");
        assert_eq!(
            parse(&payload).unwrap().models[0].selector.as_deref(),
            Some("gemini-4-hydrogen-low")
        );
        payload["defaultAgentModelId"] = json!("gemini-4-argon-medium");
        payload["models"]
            .as_object_mut()
            .unwrap()
            .remove("gemini-4-hydrogen-medium");
        assert_eq!(
            parse(&payload).unwrap().models[0].selector.as_deref(),
            Some("gemini-4-hydrogen-high")
        );
    }

    #[test]
    fn agent_families_keep_real_selectors_alongside_image_models() {
        let payload = json!({
            "defaultAgentModelId": "gemini-3.8-flash-low",
            "agentModelSorts": [{"groups": [{"modelIds": [
                "gemini-3.8-flash-high", "gemini-3.8-flash-low",
                "gemini-pro-agent", "gemini-3.1-pro-low", "disabled"
            ]}, {"modelIds": ["gemini-3.8-flash-high"]}]}],
            "deprecatedModelIds": {
                "gemini-3.1-pro-high": {"newModelId": "gemini-pro-agent"}
            },
            "imageGenerationModelIds": ["gemini-3.1-flash-image"],
            "models": {
                "gemini-3.8-flash-high": {"displayName": "Gemini 3.8 Flash (High)", "model": "OPAQUE_A", "supportsImages": true, "maxTokens": 1048576, "supportsThinking": true, "thinkingLevel": 2, "apiProvider": 26, "modelProvider": 4},
                "gemini-3.8-flash-low": {"displayName": "Gemini 3.8 Flash (Low)", "model": "OPAQUE_B", "maxTokens": 131072, "supportsThinking": true, "thinkingLevel": 1, "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX", "modelProvider": "MODEL_PROVIDER_GOOGLE"},
                "gemini-pro-agent": {"displayName": "Gemini 3.1 Pro (High)", "model": "MODEL_M16"},
                "gemini-3.1-pro-low": {"displayName": "Gemini 3.1 Pro (Low)"},
                "gemini-3.1-pro-high": {"displayName": "Gemini 3.1 Pro (High)", "model": "MODEL_M37"},
                "gemini-3.1-flash-image": {"displayName": "Gemini 3.1 Flash Image"},
                "gemini-2.5-pro": {"displayName": "Gemini 2.5 Pro"},
                "disabled": {"disabled": true}
            }
        });
        let result = parse(&payload).unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [
                "gemini-3.1-pro",
                "gemini-3.8-flash",
                "gemini-3.1-flash-image"
            ]
        );
        let flash = &result.models[1];
        assert_eq!(flash.display_name, "Gemini 3.8 Flash");
        assert_eq!(flash.selector.as_deref(), Some("gemini-3.8-flash-low"));
        assert_eq!(flash.metadata["reasoning_efforts"], json!(["low", "high"]));
        assert_eq!(flash.metadata["limit"]["context"], 91072);
        assert_eq!(flash.metadata["modalities"]["input"], json!(["text"]));
        let table = &flash.metadata[selector::EXTENSION_KEY];
        assert_eq!(table["variants"][0]["metadata"]["limit"]["context"], 256000);
        let low = selector::resolve(table, None).unwrap();
        assert_eq!(low.model_enum, Some("OPAQUE_B"));
        assert_eq!(
            low.api_provider,
            Some(&json!("API_PROVIDER_ANTHROPIC_VERTEX"))
        );
        assert_eq!(low.model_provider, Some(&json!("MODEL_PROVIDER_GOOGLE")));
        let high = selector::resolve(
            table,
            Some(
                &stravia_protocol_contract::thinking::TargetThinkingControl::Effort {
                    value: "high".into(),
                },
            ),
        )
        .unwrap();
        assert_eq!(high.model_enum, Some("OPAQUE_A"));
        assert_eq!(high.api_provider, Some(&json!(26)));
        assert_eq!(high.model_provider, Some(&json!(4)));
        let pro = &result.models[0];
        assert_eq!(pro.display_name, "Gemini 3.1 Pro");
        assert_eq!(pro.selector.as_deref(), Some("gemini-pro-agent"));
        let legacy = selector::resolve(&pro.metadata[selector::EXTENSION_KEY], None).unwrap();
        assert_eq!(legacy.id, "gemini-pro-agent");
        assert_eq!(legacy.api_provider, None);
        assert_eq!(legacy.model_provider, None);
        let image = &result.models[2];
        assert_eq!(image.selector.as_deref(), Some("gemini-3.1-flash-image"));
        assert_eq!(image.capabilities, ["media_image"]);
        assert_eq!(
            image.metadata["modalities"],
            json!({"input": ["text"], "output": ["image"]})
        );
    }

    #[test]
    fn image_only_catalog_preserves_advertised_ids_without_details() {
        for sorts in [None, Some(json!([]))] {
            let mut payload = json!({
                "imageGenerationModelIds": ["image-low", "image-high", "missing"],
                "models": {
                    "image-low": {"displayName": "Low", "supportsImages": true, "maxTokens": 8192},
                    "image-high": {"displayName": ""}
                }
            });
            if let Some(sorts) = sorts {
                payload["agentModelSorts"] = sorts;
            }
            let result = parse(&payload).unwrap();
            assert_eq!(
                result
                    .models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>(),
                ["image-low", "image-high", "missing"]
            );
            for model in &result.models {
                assert_eq!(model.selector.as_deref(), Some(model.id.as_str()));
                assert_eq!(model.capabilities, ["media_image"]);
                assert_eq!(model.metadata["modalities"]["output"], json!(["image"]));
                assert!(!model.metadata.contains_key(selector::EXTENSION_KEY));
            }
            assert_eq!(result.models[0].display_name, "Low");
            assert_eq!(result.models[0].metadata["limit"]["context"], 8192);
            assert_eq!(
                result.models[0].metadata["modalities"]["input"],
                json!(["text", "image"])
            );
            assert_eq!(result.models[1].display_name, "image-high");
            assert_eq!(result.models[2].display_name, "missing");
            assert_eq!(
                result.models[2].metadata["modalities"]["input"],
                json!(["text"])
            );
        }
    }

    #[test]
    fn image_ids_deduplicate_reroutes_and_filter_disabled_targets() {
        let mut payload = json!({
            "imageGenerationModelIds": ["", " ", "old", "live", "old", "disabled", "retired"],
            "deprecatedModelIds": {
                "old": {"newModelId": "live"},
                "retired": {"newModelId": "disabled"}
            },
            "models": {"live": {}, "disabled": {"disabled": true}}
        });
        let result = parse(&payload).unwrap();
        assert_eq!(result.models.len(), 1);
        assert_eq!(result.models[0].id, "live");
        assert_eq!(result.models[0].selector.as_deref(), Some("live"));
        payload["deprecatedModelIds"]["live"] = json!({"newModelId": "old"});
        assert!(parse(&payload).is_none());
    }

    #[test]
    fn image_capability_merges_only_exact_agent_ids_and_keeps_infer_selectors() {
        let result = parse(&json!({
            "defaultAgentModelId": "dual-high",
            "agentModelSorts": [{"groups": [{"modelIds": ["dual-low", "dual-high", "vision"]}]}],
            "imageGenerationModelIds": ["dual", "dual-high"],
            "models": {
                "dual": {"supportsImages": true},
                "dual-low": {},
                "dual-high": {},
                "vision": {"supportsImages": true}
            }
        }))
        .unwrap();
        let dual = result
            .models
            .iter()
            .find(|model| model.id == "dual")
            .unwrap();
        assert_eq!(dual.capabilities, ["infer", "media_image"]);
        assert_eq!(dual.selector.as_deref(), Some("dual"));
        assert_eq!(
            dual.metadata["modalities"]["output"],
            json!(["text", "image"])
        );
        assert_eq!(
            selector::resolve(&dual.metadata[selector::EXTENSION_KEY], None)
                .unwrap()
                .id,
            "dual-high"
        );
        let image = result
            .models
            .iter()
            .find(|model| model.id == "dual-high")
            .unwrap();
        assert_eq!(image.capabilities, ["media_image"]);
        let vision = result
            .models
            .iter()
            .find(|model| model.id == "vision")
            .unwrap();
        assert_eq!(vision.capabilities, ["infer"]);
        assert_eq!(
            vision.metadata["modalities"],
            json!({"input": ["text", "image"], "output": ["text"]})
        );
    }

    #[test]
    fn reroutes_agent_references_and_rejects_cycles() {
        let mut payload = json!({
            "agentModelSorts": [{"groups": [{"modelIds": ["old", "live"]}]}],
            "deprecatedModelIds": {"old": {"newModelId": "live"}},
            "models": {"old": {}, "live": {"displayName": "Live"}}
        });
        let result = parse(&payload).unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["live"]
        );
        payload["deprecatedModelIds"]["live"] = json!({"newModelId": "old"});
        assert!(parse(&payload).is_none());
    }

    #[test]
    fn search_only_catalog_preserves_real_ids_and_provider() {
        let result = parse(&json!({
            "webSearchModelIds": ["web-one", "web-two"],
            "models": {"web-one": {"displayName": "Web One", "apiProvider": "provider"}}
        }))
        .unwrap();
        assert_eq!(result.models.len(), 2);
        assert_eq!(result.models[0].id, "web-one");
        assert_eq!(result.models[0].selector.as_deref(), Some("web-one"));
        assert_eq!(result.models[0].display_name, "Web One");
        assert_eq!(result.models[0].capabilities, ["search"]);
        assert_eq!(
            result.models[0].metadata["antigravity_search"],
            json!({"model_id": "web-one", "api_provider": "provider"})
        );
        assert_eq!(result.models[1].selector.as_deref(), Some("web-two"));
        assert_eq!(result.models[1].capabilities, ["search"]);
        assert!(
            parse(&json!({"webSearchModelIds": [], "models": {}}))
                .unwrap()
                .models
                .is_empty()
        );
        assert!(
            parse(&json!({"agentModelSorts": [], "models": {}}))
                .unwrap()
                .models
                .is_empty()
        );
    }

    #[test]
    fn search_merges_exact_single_identity_without_rewriting_selector() {
        let result = parse(&json!({
            "agentModelSorts": [{"groups": [{"modelIds": ["shared"]}]}],
            "imageGenerationModelIds": ["shared"],
            "webSearchModelIds": ["shared"],
            "models": {"shared": {"apiProvider": 7}}
        }))
        .unwrap();
        assert_eq!(result.models.len(), 1);
        let model = &result.models[0];
        assert_eq!(model.capabilities, ["infer", "media_image", "search"]);
        assert_eq!(model.selector.as_deref(), Some("shared"));
        assert_eq!(
            model.metadata["antigravity_search"],
            json!({"model_id": "shared", "api_provider": 7})
        );
        assert_eq!(
            selector::resolve(&model.metadata[selector::EXTENSION_KEY], None)
                .unwrap()
                .id,
            "shared"
        );
    }

    #[test]
    fn search_ids_filter_empty_disabled_and_duplicate_reroutes() {
        let result = parse(&json!({
            "webSearchModelIds": ["", " ", "old", "live", "old", "disabled", "retired"],
            "deprecatedModelIds": {"old": {"newModelId": "live"}, "retired": {"newModelId": "disabled"}},
            "models": {"live": {}, "disabled": {"disabled": true}}
        })).unwrap();
        assert_eq!(result.models.len(), 1);
        assert_eq!(result.models[0].id, "live");
        assert_eq!(result.models[0].capabilities, ["search"]);
    }

    #[test]
    fn search_effort_id_does_not_grant_search_to_agent_family() {
        let result = parse(&json!({
            "defaultAgentModelId": "dual-low",
            "agentModelSorts": [{"groups": [{"modelIds": ["dual-low", "dual-high"]}]}],
            "webSearchModelIds": ["dual-high"],
            "models": {"dual-low": {}, "dual-high": {"apiProvider": "web"}}
        }))
        .unwrap();
        let family = result
            .models
            .iter()
            .find(|model| model.id == "dual")
            .unwrap();
        assert_eq!(family.capabilities, ["infer"]);
        assert_eq!(family.selector.as_deref(), Some("dual-low"));
        assert_eq!(
            selector::resolve(&family.metadata[selector::EXTENSION_KEY], None)
                .unwrap()
                .id,
            "dual-low"
        );
        let search = result
            .models
            .iter()
            .find(|model| model.id == "dual-high")
            .unwrap();
        assert_eq!(search.capabilities, ["search"]);
        assert_eq!(search.selector.as_deref(), Some("dual-high"));
        assert_eq!(
            search.metadata["antigravity_search"],
            json!({"model_id": "dual-high", "api_provider": "web"})
        );
    }

    #[test]
    fn search_family_id_collision_preserves_agent_selection_table() {
        let mut payload = json!({
            "defaultAgentModelId": "dual-low",
            "agentModelSorts": [{"groups": [{"modelIds": ["dual-low", "dual-high"]}]}],
            "models": {"dual": {"apiProvider": "web"}, "dual-low": {}, "dual-high": {}}
        });
        let before = parse(&payload).unwrap();
        payload["webSearchModelIds"] = json!(["dual"]);
        let after = parse(&payload).unwrap();
        assert_eq!(after.models.len(), 1);
        let family = &after.models[0];
        assert_eq!(family.id, "dual");
        assert_eq!(family.capabilities, ["infer", "search"]);
        assert_eq!(family.selector, before.models[0].selector);
        assert_eq!(family.selector.as_deref(), Some("dual-low"));
        assert_eq!(
            family.metadata[selector::EXTENSION_KEY],
            before.models[0].metadata[selector::EXTENSION_KEY]
        );
        assert_eq!(
            family.metadata["antigravity_search"],
            json!({"model_id": "dual", "api_provider": "web"})
        );
    }

    #[test]
    fn identical_names_do_not_merge_unrelated_identities() {
        let result = parse(&json!({
            "agentModelSorts": [{"groups": [{"modelIds": ["first", "second"]}]}],
            "models": {
                "first": {"displayName": "Same", "model": "SAME_ENUM"},
                "second": {"displayName": "Same", "model": "SAME_ENUM"}
            }
        }))
        .unwrap();
        assert_eq!(
            result
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn filters_orchestrator_models_from_ccpa_catalog() {
        let result = parse(&json!({
            "defaultAgentModelId": "gemini-pro-orchestrator",
            "agentModelSorts": [{"groups": [{"modelIds": [
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator-neon",
                "gemini-pro-coordinator",
                "gemini-flash-worker-agy",
                "gemini-4-orch-high",
                "legacy-orch-alias",
                "opaque-orch-display",
                "plan-exec-inline",
                "plan-exec-shared",
                "plan-exec-overridden",
                "plan-exec-ignored",
                "gemini-4-neon-high",
                "gemini-4-hydrogen-medium",
                "gemini-4-hydrogen-high",
                "pytorch-1"
            ]}]}],
            "deprecatedModelIds": {
                "legacy-orch-alias": {"newModelId": "gemini-pro-orchestrator-argon"}
            },
            "imageGenerationModelIds": ["gemini-pro-orchestrator", "gemini-3.1-flash-image"],
            "webSearchModelIds": ["gemini-pro-coordinator", "search-ok"],
            "sharedModelExperiments": {
                "exp-plan-exec": {
                    "experiments": {
                        "plan-execute-config": {
                            "stringValue": "{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"
                        }
                    }
                }
            },
            "models": {
                "gemini-pro-orchestrator": {"displayName": "Orchestrator"},
                "gemini-pro-orchestrator-neon": {"displayName": "Orchestrator (Neon)"},
                "gemini-pro-orchestrator-argon": {"displayName": "Orchestrator (Argon)"},
                "gemini-pro-coordinator": {"displayName": "Coordinator"},
                "gemini-flash-worker-agy": {"displayName": "Gemini 4 Hydrogen (Orchestrator)"},
                "gemini-4-orch-high": {"displayName": "Gemini 4 (High)"},
                "opaque-orch-display": {"displayName": "Gemini 4 Hydrogen (Orchestrator)"},
                "plan-exec-inline": {
                    "displayName": "Gemini Experimental",
                    "modelExperiments": {
                        "experiments": {
                            "plan-execute-config": {
                                "stringValue": "{\"executionModel\": \"MODEL_PLACEHOLDER_M669\"}"
                            }
                        }
                    }
                },
                "plan-exec-shared": {
                    "displayName": "Gemini Shared PlanExec",
                    "modelExperimentIds": ["exp-plan-exec"]
                },
                "plan-exec-overridden": {
                    "displayName": "Regular Overridden",
                    "modelExperimentIds": ["exp-plan-exec"],
                    "modelExperiments": {
                        "experiments": {
                            "plan-execute-config": {"stringValue": ""}
                        }
                    }
                },
                "plan-exec-ignored": {
                    "displayName": "Regular Ignored",
                    "modelExperimentIds": ["exp-plan-exec"],
                    "ignoreExperimentNames": ["plan-execute-config"]
                },
                "gemini-4-neon-high": {"displayName": "Gemini 4 Neon (High)"},
                "gemini-4-hydrogen-medium": {"displayName": "Gemini 4 Hydrogen (Medium)"},
                "gemini-4-hydrogen-high": {"displayName": "Gemini 4 Hydrogen (High)"},
                "pytorch-1": {"displayName": "Torch Preview"},
                "gemini-3.1-flash-image": {"displayName": "Gemini 3.1 Flash Image"},
                "search-ok": {"displayName": "Search"}
            }
        }))
        .unwrap();

        let ids: Vec<&str> = result
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "gemini-4-hydrogen",
                "gemini-4-neon",
                "plan-exec-ignored",
                "plan-exec-overridden",
                "pytorch-1",
                "gemini-3.1-flash-image",
                "search-ok",
            ]
        );
        let hydrogen = result
            .models
            .iter()
            .find(|model| model.id == "gemini-4-hydrogen")
            .unwrap();
        assert_eq!(
            hydrogen.selector.as_deref(),
            Some("gemini-4-hydrogen-medium")
        );
    }

    #[test]
    fn agy_compaction_threshold_matches_checkpoint_config_formula() {
        // Vertex/Gemini 1M with 64K output → 1_048_576 - 65_536 = 983_040 → capped at 256_000.
        assert_eq!(
            agy_compaction_threshold(1_048_576, Some(65_536), Some(&json!(24))),
            256_000
        );
        assert_eq!(
            agy_compaction_threshold(
                1_048_576,
                Some(65_536),
                Some(&json!("API_PROVIDER_GOOGLE_VERTEX"))
            ),
            256_000
        );
        // Anthropic Vertex 200K with 64K output → 200_000 - 64_000 = 136_000 (< 256K cap).
        assert_eq!(
            agy_compaction_threshold(200_000, Some(64_000), Some(&json!(26))),
            136_000
        );
        // Anthropic Vertex 200K with small output (<40K) → uses 40K min reserve → 160_000.
        assert_eq!(
            agy_compaction_threshold(
                200_000,
                Some(16_384),
                Some(&json!("API_PROVIDER_ANTHROPIC_VERTEX"))
            ),
            160_000
        );
        // Anthropic Vertex 1M with 64K output → 936_000 → capped at 256_000.
        assert_eq!(
            agy_compaction_threshold(1_000_000, Some(64_000), Some(&json!(26))),
            256_000
        );
        // Omitted apiProvider defaults to Vertex/Gemini/Anthropic cap (e.g. aicode fetchConfig).
        assert_eq!(
            agy_compaction_threshold(1_048_576, Some(65_536), None),
            256_000
        );
        // Non-{3,24,26} explicit apiProvider uses uncapped budget (GetDefaultCheckpointConfigForModel).
        assert_eq!(
            agy_compaction_threshold(400_000, Some(32_000), Some(&json!(31))),
            360_000
        );
        // Small context <= reserve preserves raw maxTokens instead of emitting 0.
        assert_eq!(agy_compaction_threshold(8_192, None, None), 8_192);
    }

    #[test]
    fn lifts_limit_context_to_highest_server_checkpointer_tier_and_clamps() {
        let payload = json!({
            "sharedModelExperiments": {
                "big_ctx": {
                    "experiments": {
                        "context-window-options": {
                            "stringValue": "{\"options\":[{\"name\":\"Default\"},{\"name\":\"256K\"},{\"name\":\"512K\"},{\"name\":\"900K\"},{\"name\":\"1M\"}]}"
                        },
                        "CASCADE_USE_EXPERIMENT_CHECKPOINTER/context-window_512K": {
                            "stringValue": "{\"enabled\":true,\"max_token_limit\":\"512000\"}"
                        },
                        "CASCADE_USE_EXPERIMENT_CHECKPOINTER/context-window_900K": {
                            "stringValue": "{\"enabled\":true}"
                        }
                    }
                }
            },
            "agentModelSorts": [{
                "groups": [{
                    "modelIds": [
                        "gemini-4-neon-high",
                        "claude-opus-5-5-high",
                        "gemini-3-flash",
                        "gemini-shared-900k",
                        "gemini-shared-ignored",
                        "claude-200k-clamped"
                    ]
                }]
            }],
            "models": {
                "gemini-4-neon-high": {
                    "displayName": "Gemini 4 Neon (High)",
                    "maxTokens": 1048576,
                    "maxOutputTokens": 262144,
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "modelExperiments": {
                        "experiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"512000\"}"
                            }
                        }
                    }
                },
                "claude-opus-5-5-high": {
                    "displayName": "Claude Opus 5.5 (High)",
                    "maxTokens": 1000000,
                    "maxOutputTokens": 128000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelExperiments": {
                        "experiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"256000\"}"
                            },
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER/claude-1m_840k": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"840000\"}"
                            },
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER/disabled_tier": {
                                "stringValue": "{\"enabled\":false,\"max_token_limit\":\"950000\"}"
                            }
                        }
                    }
                },
                "gemini-3-flash": {
                    "displayName": "Gemini 3 Flash",
                    "maxTokens": 1048576,
                    "maxOutputTokens": 65536,
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "modelExperiments": {
                        "experiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER": {
                                "stringValue": "{\"enabled\":true,\"max_token_limit\":\"128000\"}"
                            }
                        }
                    }
                },
                "gemini-shared-900k": {
                    "displayName": "Gemini Shared 900K",
                    "maxTokens": 1048576,
                    "maxOutputTokens": 65536,
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "modelExperimentIds": ["big_ctx"]
                },
                "gemini-shared-ignored": {
                    "displayName": "Gemini Shared Ignored",
                    "maxTokens": 1048576,
                    "maxOutputTokens": 65536,
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "modelExperimentIds": ["big_ctx"],
                    "ignoreExperimentNames": [
                        "CASCADE_USE_EXPERIMENT_CHECKPOINTER/context-window_900K"
                    ]
                },
                "claude-200k-clamped": {
                    "displayName": "Claude 200K Clamped",
                    "maxTokens": 200000,
                    "maxOutputTokens": 64000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelExperiments": {
                        "experiments": {
                            "CASCADE_USE_EXPERIMENT_CHECKPOINTER/context-window_512K": {
                                "stringValue": "{\"enabled\":true,\"maxTokenLimit\":512000}"
                            }
                        }
                    }
                }
            }
        });
        let discovered = parse(&payload).unwrap();
        let limit_of = |id: &str| {
            discovered
                .models
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .metadata["limit"]["context"]
                .as_i64()
                .unwrap()
        };
        assert_eq!(limit_of("gemini-4-neon"), 512_000);
        assert_eq!(limit_of("claude-opus-5-5"), 840_000);
        assert_eq!(limit_of("gemini-3-flash"), 128_000);
        // 1M option has no backing checkpointer entry so it is ignored; 900K wins and fits ceiling 983_040.
        assert_eq!(limit_of("gemini-shared-900k"), 900_000);
        // 900K ignored via ignoreExperimentNames → 512K wins.
        assert_eq!(limit_of("gemini-shared-ignored"), 512_000);
        // 512K exceeds 200_000 - 64_000 ceiling → clamped to 136_000.
        assert_eq!(limit_of("claude-200k-clamped"), 136_000);
    }
}
