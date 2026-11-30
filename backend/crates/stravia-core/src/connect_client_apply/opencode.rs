use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, input_modalities, json_plan, output_modalities, parse_json, upsert_json_path,
    xdg_config_root,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.config/opencode/opencode.json"], |environment| {
        Ok([xdg_config_root(environment)?
            .join("opencode")
            .join("opencode.json")])
    })?;
    let mut document = parse_json(&path, existing_files.get(&path), false)?;
    let provider = json!({
        "npm": "@ai-sdk/open-responses",
        "models": open_responses_models(input),
        "options": {
            "name": "stravia",
            "url": format!("{}/v1/responses", input.host.trim_end_matches('/')),
            "apiKey": input.api_key,
        },
    });
    upsert_json_path(
        &mut document,
        &["provider", "stravia"],
        provider.clone(),
        &path,
    )?;
    json_plan(
        path,
        document,
        json!({ "provider": { "stravia": provider } }),
    )
}

fn open_responses_models(input: &ConnectClientApplyInput) -> JsonValue {
    JsonValue::Object(JsonMap::from_iter(input.models.iter().map(|model| {
        let variants = JsonMap::from_iter(model.supported_thinking_levels.iter().map(|level| {
            let effort = if level == "off" {
                "none".to_owned()
            } else {
                level.clone()
            };
            (effort.clone(), json!({ "reasoningEffort": effort }))
        }));
        let mut value = JsonMap::from_iter([
            (
                "reasoning".to_owned(),
                json!(
                    model
                        .supported_thinking_levels
                        .iter()
                        .any(|level| level != "off")
                ),
            ),
            ("variants".to_owned(), JsonValue::Object(variants)),
            (
                "modalities".to_owned(),
                json!({
                    "input": input_modalities(model, input.transparent_image_input_enabled),
                    "output": output_modalities(model),
                }),
            ),
        ]);
        if let Some(default_level) = model
            .default_thinking_level
            .as_deref()
            .filter(|level| *level != "off")
        {
            value.insert(
                "options".to_owned(),
                json!({ "reasoningEffort": default_level }),
            );
        }
        if let Some(context) = model.context_window {
            // OpenCode `ProviderConfig.models.*.limit` schema 要求同时提供 `context` 与 `output`；
            // `output: 0` 表示不人为截断，由 OpenCode 按默认上限处理。
            value.insert(
                "limit".to_owned(),
                json!({ "context": context, "output": 0 }),
            );
        }
        (model.model_id.clone(), JsonValue::Object(value))
    })))
}

#[cfg(test)]
mod tests {
    use crate::connect_client_apply::tests::{model, standard_input};
    use crate::connect_client_apply::{ConnectClientId, preview_connect_client_apply};

    #[test]
    fn opencode_uses_model_defaults_without_changing_effort_variants() {
        let defaults = [
            (Some("off"), None),
            (Some("minimal"), Some("minimal")),
            (Some("low"), Some("low")),
            (Some("medium"), Some("medium")),
            (Some("high"), Some("high")),
            (Some("xhigh"), Some("xhigh")),
            (Some("max"), Some("max")),
            (None, None),
        ];
        let mut input = standard_input(ConnectClientId::Opencode);
        input.models = defaults
            .iter()
            .enumerate()
            .map(|(index, (default, _))| {
                let mut model = model(&format!("route-{index}"), "Route");
                model.default_thinking_level = default.map(str::to_owned);
                model.supported_thinking_levels =
                    vec!["off".to_owned(), "medium".to_owned(), "max".to_owned()];
                model
            })
            .collect();
        let plan = preview_connect_client_apply(&input).expect("OpenCode preview");
        let (_, preview) = plan.preview.split_once('\n').expect("config path header");
        let document: serde_json::Value = serde_json::from_str(preview).expect("OpenCode JSON");
        for (index, (_, expected)) in defaults.into_iter().enumerate() {
            let model = &document["provider"]["stravia"]["models"][format!("route-{index}")];
            match expected {
                Some(level) => assert_eq!(model["options"]["reasoningEffort"], level),
                None => assert!(model.get("options").is_none()),
            }
            assert_eq!(
                model["limit"],
                serde_json::json!({ "context": 200_000, "output": 0 }),
            );
            assert_eq!(
                model["variants"],
                serde_json::json!({
                    "none": { "reasoningEffort": "none" },
                    "medium": { "reasoningEffort": "medium" },
                    "max": { "reasoningEffort": "max" },
                }),
            );
        }
    }
}
