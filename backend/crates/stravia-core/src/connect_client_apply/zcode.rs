use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, ensure_json_array_field, ensure_json_object_field, error, insert_optional_context,
    json_plan, parse_json, user_home,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

const ZCODE_PROVIDER_CONFIG_SCHEMA_VERSION: u64 = 1;
const ZCODE_STRAVIA_PROVIDER_ID: &str = "custom:stravia";

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.zcode/v2/provider_config.json"], |environment| {
        Ok([user_home(environment)?
            .join(".zcode")
            .join("v2")
            .join("provider_config.json")])
    })?;
    let mut document = match existing_files.get(&path) {
        None => json!({
            "schemaVersion": ZCODE_PROVIDER_CONFIG_SCHEMA_VERSION,
            "config": {
                "providerConfigRules": { "providerRules": [] },
                "modelConfigRules": {
                    "providerModelRules": [],
                    "manualProviderModelRules": [],
                },
            },
        }),
        Some(bytes) => {
            let mut parsed = parse_json(&path, Some(bytes), false)?;
            let root = parsed.as_object_mut().ok_or_else(|| {
                error(
                    "merge_error",
                    "ZCode provider_config.json must contain a JSON object",
                    Some(&path),
                )
            })?;
            if root.is_empty() {
                root.insert(
                    "schemaVersion".to_owned(),
                    json!(ZCODE_PROVIDER_CONFIG_SCHEMA_VERSION),
                );
            } else if root.get("schemaVersion").and_then(JsonValue::as_u64)
                != Some(ZCODE_PROVIDER_CONFIG_SCHEMA_VERSION)
            {
                return Err(error(
                    "merge_error",
                    "Unsupported ZCode provider_config.json schemaVersion (expected 1)",
                    Some(&path),
                ));
            }
            parsed
        }
    };

    let model_ids = input
        .models
        .iter()
        .map(|model| json!(model.model_id))
        .collect::<Vec<_>>();
    let mut provider_config = JsonMap::from_iter([
        ("group".to_owned(), json!("standard-personal")),
        (
            "access".to_owned(),
            json!({
                "type": "api-key",
                "apiKey": input.api_key,
            }),
        ),
        (
            "api".to_owned(),
            json!({
                "type": "openai-responses",
                "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
            }),
        ),
    ]);
    if !model_ids.is_empty() {
        provider_config.insert(
            "personalModelIds".to_owned(),
            JsonValue::Array(model_ids.clone()),
        );
        provider_config.insert("modelOrder".to_owned(), JsonValue::Array(model_ids));
    }
    let provider_rule = json!({
        "providerId": ZCODE_STRAVIA_PROVIDER_ID,
        "providerName": "Stravia",
        "enabled": true,
        "config": JsonValue::Object(provider_config),
    });
    let model_rules = zcode_model_rules(input);

    let config = ensure_json_object_field(&mut document, "config", &path)?;
    {
        let provider_config_rules = ensure_json_object_field(config, "providerConfigRules", &path)?;
        let provider_rules =
            ensure_json_array_field(provider_config_rules, "providerRules", &path)?;
        let mut updated = false;
        let mut kept = Vec::with_capacity(provider_rules.len() + 1);
        for item in provider_rules.drain(..) {
            if item.get("providerId").and_then(JsonValue::as_str) == Some(ZCODE_STRAVIA_PROVIDER_ID)
            {
                if !updated {
                    kept.push(provider_rule.clone());
                    updated = true;
                }
            } else {
                kept.push(item);
            }
        }
        if !updated {
            kept.push(provider_rule.clone());
        }
        *provider_rules = kept;
    }
    {
        let model_config_rules = ensure_json_object_field(config, "modelConfigRules", &path)?;
        // ZCode 拒绝同一 (providerId, modelId) 同时出现在 providerModelRules 与
        // manualProviderModelRules 中；更新 Stravia 规则时同步清理旧的手动条目。
        let manual_rules =
            ensure_json_array_field(model_config_rules, "manualProviderModelRules", &path)?;
        manual_rules.retain(|item| {
            item.get("providerId").and_then(JsonValue::as_str) != Some(ZCODE_STRAVIA_PROVIDER_ID)
        });
        let smart_rules = ensure_json_array_field(model_config_rules, "providerModelRules", &path)?;
        smart_rules.retain(|item| {
            item.get("providerId").and_then(JsonValue::as_str) != Some(ZCODE_STRAVIA_PROVIDER_ID)
        });
        smart_rules.extend(model_rules.clone());
    }

    json_plan(
        path,
        document,
        json!({
            "schemaVersion": ZCODE_PROVIDER_CONFIG_SCHEMA_VERSION,
            "config": {
                "providerConfigRules": {
                    "providerRules": [provider_rule],
                },
                "modelConfigRules": {
                    "providerModelRules": model_rules,
                    "manualProviderModelRules": [],
                },
            },
        }),
    )
}

fn zcode_model_rules(input: &ConnectClientApplyInput) -> Vec<JsonValue> {
    input
        .models
        .iter()
        .map(|model| {
            let mut properties = JsonMap::from_iter([(
                "inputFormat".to_owned(),
                json!({
                    "supportsText": true,
                    "supportsImage": input.transparent_image_input_enabled || model.supports_image_input,
                }),
            )]);
            insert_optional_context(&mut properties, model, "contextWindow");
            let mut config = json!({"properties": properties});
            if let Some(output) = model.max_output_tokens.filter(|n| *n > 0) {
                config["optionSpecs"] = json!({"maxOutputTokens": {"max": output}});
            }
            json!({
                "providerId": ZCODE_STRAVIA_PROVIDER_ID,
                "modelId": model.model_id,
                "config": config,
            })
        })
        .collect()
}
