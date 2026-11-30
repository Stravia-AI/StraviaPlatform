use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, input_modalities, insert_optional_context, json_plan, parse_json,
    require_absolute_root, upsert_json_path, user_home,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.pi/agent/models.json"], |environment| {
        let root = environment
            .get("PI_CODING_AGENT_DIR")
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or(user_home(environment)?.join(".pi").join("agent"));
        let root = require_absolute_root(root, "PI_CODING_AGENT_DIR")?;
        Ok([root.join("models.json")])
    })?;
    let mut document = parse_json(&path, existing_files.get(&path), false)?;
    let models = input
        .models
        .iter()
        .map(|model| {
            let reasoning = model
                .supported_thinking_levels
                .iter()
                .any(|level| level != "off");
            let modalities = input_modalities(model, input.transparent_image_input_enabled);
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                ("reasoning".to_owned(), json!(reasoning)),
                ("input".to_owned(), json!(modalities)),
            ]);
            insert_optional_context(&mut value, model, "contextWindow");
            JsonValue::Object(value)
        })
        .collect::<Vec<_>>();
    let provider = json!({
        "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
        "apiKey": input.api_key,
        "api": "openai-responses",
        "authHeader": true,
        "models": models,
    });
    upsert_json_path(
        &mut document,
        &["providers", "stravia"],
        provider.clone(),
        &path,
    )?;
    json_plan(
        path,
        document,
        json!({ "providers": { "stravia": provider } }),
    )
}
