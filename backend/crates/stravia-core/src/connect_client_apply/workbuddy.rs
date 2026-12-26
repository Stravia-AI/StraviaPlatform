use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{ConfigPaths, error, json_plan, user_home};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.workbuddy/models.json"], |environment| {
        Ok([user_home(environment)?
            .join(".workbuddy")
            .join("models.json")])
    })?;
    let mut models = match existing_files.get(&path) {
        None => Vec::new(),
        Some(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|cause| error("parse_error", cause.to_string(), Some(&path)))?;
            serde_json::from_str::<Vec<JsonValue>>(text)
                .map_err(|cause| error("parse_error", cause.to_string(), Some(&path)))?
        }
    };
    models.retain(|model| model.get("vendor").and_then(JsonValue::as_str) != Some("Stravia"));
    let owned_models = workbuddy_models(input);
    models.extend(owned_models.clone());
    json_plan(
        path,
        JsonValue::Array(models),
        JsonValue::Array(owned_models),
    )
}

// 旧版 models.json 数组未确认支持逐模型输出上限，不套用新版格式。
fn workbuddy_models(input: &ConnectClientApplyInput) -> Vec<JsonValue> {
    input
        .models
        .iter()
        .map(|model| {
            let efforts = model
                .supported_thinking_levels
                .iter()
                .filter(|level| level.as_str() != "off")
                .cloned()
                .collect::<Vec<_>>();
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                ("vendor".to_owned(), json!("Stravia")),
                ("api".to_owned(), json!("openai-responses")),
                (
                    "url".to_owned(),
                    json!(format!("{}/v1", input.host.trim_end_matches('/'))),
                ),
                ("apiKey".to_owned(), json!(input.api_key)),
                ("supportsToolCall".to_owned(), json!(true)),
                (
                    "supportsImages".to_owned(),
                    json!(input.transparent_image_input_enabled || model.supports_image_input),
                ),
                ("supportsReasoning".to_owned(), json!(!efforts.is_empty())),
                ("useCustomProtocol".to_owned(), json!(false)),
            ]);
            if !efforts.is_empty() {
                value.insert(
                    "reasoning".to_owned(),
                    json!({ "supportedEfforts": efforts }),
                );
            }
            JsonValue::Object(value)
        })
        .collect()
}
