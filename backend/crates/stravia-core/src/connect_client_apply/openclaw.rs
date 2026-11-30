use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, configured_root, input_modalities, insert_optional_context, json_plan, parse_json,
    upsert_json_path,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] =
        paths.resolve(["~/.openclaw/openclaw.json"], |environment| {
            Ok([
                configured_root(environment, "OPENCLAW_STATE_DIR", ".openclaw")?
                    .join("openclaw.json"),
            ])
        })?;
    let mut document = parse_json(&path, existing_files.get(&path), true)?;
    let provider = json!({
        "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
        "apiKey": input.api_key,
        "api": "openai-responses",
        "models": input.models.iter().map(|model| {
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                (
                    "reasoning".to_owned(),
                    json!(
                        model
                            .supported_thinking_levels
                            .iter()
                            .any(|level| level != "off")
                    ),
                ),
                (
                    "input".to_owned(),
                    json!(input_modalities(model, input.transparent_image_input_enabled)),
                ),
                // 开启自定义 Responses Provider 的增量续接（`store: true` + `previous_response_id`）；
                // OpenClaw 的 Responses WebSocket 仅限官方 `api.openai.com`，因此自定义网关走 HTTP 续接。
                (
                    "compat".to_owned(),
                    json!({ "supportsResponsesContinuation": true }),
                ),
            ]);
            insert_optional_context(&mut value, model, "contextWindow");
            JsonValue::Object(value)
        }).collect::<Vec<_>>(),
    });
    upsert_json_path(
        &mut document,
        &["models", "providers", "stravia"],
        provider.clone(),
        &path,
    )?;
    json_plan(
        path,
        document,
        json!({ "models": { "providers": { "stravia": provider } } }),
    )
}
