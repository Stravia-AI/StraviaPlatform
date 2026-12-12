use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, configured_root, input_modalities, insert_optional_context, parse_yaml,
    parse_yaml_sequence, serialize_yaml, upsert_json_path,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan, ConnectClientModel,
    PlannedConnectClientFile,
};

const DSH_PI_AI_ENTRY_ID: &str = "llm-pi-ai";
const DSH_PI_AI_PLUGIN_NAME: &str = "@deepseek-ai/dsh-llm-pi-ai";
const DSH_STRAVIA_PROVIDER_ENTRY_ID: &str = "llm-pi-ai-stravia";
const DSH_PI_AI_PROVIDER_PLUGIN_NAME: &str = "@deepseek-ai/dsh-llm-pi-ai/provider";

fn deepseek_harness_reasoning_efforts(
    model: &ConnectClientModel,
) -> Option<JsonMap<String, JsonValue>> {
    let mut efforts = JsonMap::new();
    let mut has_non_off = false;
    for level in &model.supported_thinking_levels {
        if !matches!(
            level.as_str(),
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            continue;
        }
        if level == "off" {
            // DSH 留空 off 会省略 reasoning.effort，无法覆盖 Route 默认思考等级；
            // 显式发 "none" 让 Stravia 入站解码为 ThinkingLevel::Off。
            efforts.insert("off".to_owned(), json!("none"));
        } else {
            has_non_off = true;
            efforts.insert(level.clone(), json!(level));
        }
    }
    has_non_off.then_some(efforts)
}

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path, credentials_path] = paths.resolve(
        ["$DSH_HOME/cordis.patch.yml", "$DSH_HOME/.credentials.yaml"],
        |environment| {
            let root = configured_root(environment, "DSH_HOME", ".dsh")?;
            Ok([
                root.join("cordis.patch.yml"),
                root.join(".credentials.yaml"),
            ])
        },
    )?;
    let mut patches = parse_yaml_sequence(&path, existing_files.get(&path))?;
    let mut credentials = parse_yaml(&credentials_path, existing_files.get(&credentials_path))?;
    let provider = json!({
        "provider": "stravia",
        "displayName": "Stravia Gateway",
        "apiKeyEnv": "STRAVIA_API_KEY",
        "api": "openai-responses",
        "baseURL": format!("{}/v1", input.host.trim_end_matches('/')),
        "models": input.models.iter().map(|model| {
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                (
                    "input".to_owned(),
                    json!(input_modalities(model, input.transparent_image_input_enabled)),
                ),
            ]);
            insert_optional_context(&mut value, model, "contextWindow");
            if let Some(efforts) = deepseek_harness_reasoning_efforts(model) {
                value.insert("reasoningEfforts".to_owned(), JsonValue::Object(efforts));
            }
            JsonValue::Object(value)
        }).collect::<Vec<_>>(),
    });
    let provider_row = json!({
        "id": DSH_STRAVIA_PROVIDER_ENTRY_ID,
        "name": DSH_PI_AI_PROVIDER_PLUGIN_NAME,
        "config": provider,
    });
    remove_legacy_dsh_stravia_provider(&mut patches);
    upsert_cordis_insert_row(&mut patches, provider_row.clone());
    upsert_json_path(&mut credentials, &["version"], json!(1), &credentials_path)?;
    upsert_json_path(
        &mut credentials,
        &["refs", "STRAVIA_API_KEY"],
        json!(input.api_key),
        &credentials_path,
    )?;
    let patch_bytes = serialize_yaml(&path, &JsonValue::Array(patches))?;
    let credentials_bytes = serialize_yaml(&credentials_path, &credentials)?;
    let patch_preview = serialize_yaml(&path, &json!([{ "insert": [provider_row] }]))?;
    let credentials_preview = serialize_yaml(
        &credentials_path,
        &json!({ "version": 1, "refs": { "STRAVIA_API_KEY": input.api_key } }),
    )?;
    let paths = vec![
        path.display().to_string(),
        credentials_path.display().to_string(),
    ];
    let root = path
        .parent()
        .expect("global config path has a parent")
        .display()
        .to_string();
    Ok(ConnectClientApplyPlan {
        downloads: Vec::new(),
        preview: format!(
            "# {}\n{}\n# {}\n{}",
            paths[0],
            String::from_utf8(patch_preview).expect("YAML serializer emits UTF-8"),
            paths[1],
            String::from_utf8(credentials_preview).expect("YAML serializer emits UTF-8"),
        ),
        files: vec![
            PlannedConnectClientFile {
                path: paths[0].clone(),
                bytes: patch_bytes,
                root: root.clone(),
            },
            PlannedConnectClientFile {
                path: paths[1].clone(),
                bytes: credentials_bytes,
                root,
            },
        ],
        paths,
    })
}

/// 清理旧版 Stravia 写入 `$DSH_HOME/cordis.patch.yml` 的 `id: llm-pi-ai` 覆盖项中的 `stravia`
/// provider：Cordis 对 `llm-pi-ai` 的 `config` 是整段替换，留下空壳覆盖项会继续覆盖用户在
/// `$DSH_HOME/profiles/<profile>/cordis.patch.yml` 里配置的其它自定义模型。
fn remove_legacy_dsh_stravia_provider(patches: &mut Vec<JsonValue>) {
    patches.retain_mut(|entry| {
        let Some(object) = entry.as_object_mut() else {
            return true;
        };
        let is_legacy_pi_ai = object.get("id").and_then(JsonValue::as_str)
            == Some(DSH_PI_AI_ENTRY_ID)
            && !object.contains_key("insert")
            && object
                .get("name")
                .is_none_or(|name| name.is_null() || name.as_str() == Some(DSH_PI_AI_PLUGIN_NAME));
        if !is_legacy_pi_ai {
            return true;
        }
        let mut removed_stravia = false;
        if let Some(config) = object.get_mut("config").and_then(JsonValue::as_object_mut) {
            let remove_providers_key = if let Some(providers) = config
                .get_mut("providers")
                .and_then(JsonValue::as_object_mut)
            {
                removed_stravia = providers.remove("stravia").is_some();
                removed_stravia && providers.is_empty()
            } else {
                false
            };
            if remove_providers_key {
                config.remove("providers");
            }
        }
        if !removed_stravia {
            return true;
        }
        let config_empty = object.get("config").is_none_or(|config| {
            config.is_null() || config.as_object().is_some_and(JsonMap::is_empty)
        });
        let only_standard_keys = object
            .keys()
            .all(|key| matches!(key.as_str(), "id" | "name" | "config"));
        !(config_empty && only_standard_keys)
    });
}

fn is_dsh_stravia_provider_row(item: &JsonValue) -> bool {
    item.as_object().is_some_and(|object| {
        object.get("id").and_then(JsonValue::as_str) == Some(DSH_STRAVIA_PROVIDER_ENTRY_ID)
            || (object.get("name").and_then(JsonValue::as_str)
                == Some(DSH_PI_AI_PROVIDER_PLUGIN_NAME)
                && object
                    .get("config")
                    .and_then(|config| config.get("provider"))
                    .and_then(JsonValue::as_str)
                    == Some("stravia"))
    })
}

fn upsert_cordis_insert_row(patches: &mut Vec<JsonValue>, row: JsonValue) {
    let mut updated = false;
    patches.retain_mut(|entry| {
        let Some(object) = entry.as_object_mut() else {
            return true;
        };
        let Some(items) = object.get_mut("insert").and_then(JsonValue::as_array_mut) else {
            return true;
        };
        let mut kept = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            if is_dsh_stravia_provider_row(&item) {
                if !updated {
                    kept.push(row.clone());
                    updated = true;
                }
            } else {
                kept.push(item);
            }
        }
        *items = kept;
        !(items.is_empty() && object.len() == 1)
    });
    if !updated {
        patches.push(json!({ "insert": [row] }));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{
        ConnectClientId, ConnectClientModel, plan_connect_client_apply,
        preview_connect_client_apply,
    };

    #[test]
    fn deepseek_harness_writes_cordis_patch_responses_api_and_reasoning_efforts() {
        let mut input = standard_input(ConnectClientId::DeepseekHarness);
        input.models = vec![
            ConnectClientModel {
                supported_thinking_levels: vec![
                    "off".to_owned(),
                    "minimal".to_owned(),
                    "low".to_owned(),
                    "medium".to_owned(),
                    "high".to_owned(),
                    "xhigh".to_owned(),
                    "max".to_owned(),
                    "custom-unknown".to_owned(),
                ],
                ..model("slow", "Slow")
            },
            ConnectClientModel {
                supported_thinking_levels: vec!["off".to_owned()],
                ..model("off-only", "Off Only")
            },
            ConnectClientModel {
                supported_thinking_levels: vec![],
                ..model("plain", "Plain")
            },
        ];

        let plan = preview_connect_client_apply(&input).expect("DeepSeek Harness preview");
        assert_eq!(
            plan.paths,
            ["$DSH_HOME/cordis.patch.yml", "$DSH_HOME/.credentials.yaml"]
        );
        let (patch_yaml, _) = plan
            .preview
            .split_once("\n# $DSH_HOME/.credentials.yaml\n")
            .expect("separate patch and credentials sections");
        let patch_yaml = patch_yaml
            .strip_prefix("# $DSH_HOME/cordis.patch.yml\n")
            .expect("cordis patch header");
        let patches: serde_json::Value =
            serde_saphyr::from_str(patch_yaml).expect("DeepSeek Harness patch YAML");
        let entries = patches.as_array().expect("patch sequence");
        assert_eq!(entries.len(), 1);
        let inserted = entries[0]["insert"].as_array().expect("insert array");
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0]["id"], "llm-pi-ai-stravia");
        assert_eq!(inserted[0]["name"], "@deepseek-ai/dsh-llm-pi-ai/provider");

        let provider = &inserted[0]["config"];
        assert_eq!(provider["provider"], "stravia");
        assert_eq!(provider["api"], "openai-responses");
        assert_eq!(
            provider["baseURL"],
            format!("{}/v1", input.host.trim_end_matches('/'))
        );
        assert!(
            provider.get("compat").is_none(),
            "DSH rejects completions-only compat keys on openai-responses routes"
        );

        let models = provider["models"].as_array().expect("models array");
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["id"], "slow");
        assert_eq!(models[0]["name"], "Slow");
        assert_eq!(
            models[0]["reasoningEfforts"],
            serde_json::json!({
                "off": "none",
                "minimal": "minimal",
                "low": "low",
                "medium": "medium",
                "high": "high",
                "xhigh": "xhigh",
                "max": "max",
            })
        );
        assert!(
            models[1].get("reasoningEfforts").is_none(),
            "DSH rejects off-only reasoningEfforts"
        );
        assert!(
            models[2].get("reasoningEfforts").is_none(),
            "DSH rejects empty reasoningEfforts"
        );
    }

    #[test]
    fn deepseek_harness_merges_existing_cordis_patch_entries_and_rejects_non_sequence() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let mut environment = environment(temporary.path());
        let dsh_home = temporary.path().join("dsh");
        environment.insert("DSH_HOME".to_owned(), dsh_home.display().to_string());
        let patch_path = dsh_home.join("cordis.patch.yml");
        let input = standard_input(ConnectClientId::DeepseekHarness);

        // 保留其他 patch 项与已有自定义 provider，以独立 `@deepseek-ai/dsh-llm-pi-ai/provider`
        // insert 行追加 Stravia，不覆写 `llm-pi-ai` 的 `providers` 字典。
        let existing = BTreeMap::from([(
            patch_path.clone(),
            b"- id: agent-default-model\n  config:\n    model: other/current\n- insert:\n    - id: custom-plugin\n      name: custom-plugin\n- id: llm-pi-ai\n  config:\n    providers:\n      other:\n        displayName: Other\n"
                .to_vec(),
        )]);
        let plan =
            plan_connect_client_apply(&input, &environment, &existing).expect("merged patch plan");
        let merged: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&plan, "cordis.patch.yml"))
                .expect("merged patch YAML");
        let entries = merged.as_array().expect("patch sequence");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["config"]["model"], "other/current");
        assert_eq!(entries[1]["insert"][0]["id"], "custom-plugin");
        assert_eq!(entries[2]["id"], "llm-pi-ai");
        assert_eq!(
            entries[2]["config"]["providers"]["other"]["displayName"],
            "Other"
        );
        assert!(entries[2]["config"]["providers"].get("stravia").is_none());
        assert_eq!(entries[3]["insert"][0]["id"], "llm-pi-ai-stravia");
        assert_eq!(
            entries[3]["insert"][0]["name"],
            "@deepseek-ai/dsh-llm-pi-ai/provider"
        );
        assert_eq!(entries[3]["insert"][0]["config"]["provider"], "stravia");
        assert_eq!(entries[3]["insert"][0]["config"]["api"], "openai-responses");

        // 重新接入时原地更新 Stravia 的 insert 行，且不会重复追加。
        let reapplied_existing = BTreeMap::from([(
            patch_path.clone(),
            planned_text(&plan, "cordis.patch.yml").into_bytes(),
        )]);
        let mut updated_input = input.clone();
        updated_input.host = "http://127.0.0.1:9999".to_owned();
        let reapplied =
            plan_connect_client_apply(&updated_input, &environment, &reapplied_existing)
                .expect("reapplied patch plan");
        let reapplied_doc: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&reapplied, "cordis.patch.yml"))
                .expect("reapplied patch YAML");
        let reapplied_entries = reapplied_doc.as_array().expect("patch sequence");
        assert_eq!(reapplied_entries.len(), 4);
        assert_eq!(
            reapplied_entries[3]["insert"][0]["config"]["baseURL"],
            "http://127.0.0.1:9999/v1"
        );

        // 迁移旧版 Stravia 写入的 `id: llm-pi-ai` 覆盖项：若只含 `stravia` 则整项移除，
        // 避免空壳 `llm-pi-ai` 覆盖 `$DSH_HOME/profiles/<profile>/cordis.patch.yml` 中的自定义模型。
        let legacy_stravia_only = BTreeMap::from([(
            patch_path.clone(),
            b"- id: agent-default-model\n  config:\n    model: other/current\n- id: llm-pi-ai\n  name: '@deepseek-ai/dsh-llm-pi-ai'\n  config:\n    providers:\n      stravia:\n        api: openai-responses\n        baseURL: http://old/v1\n"
                .to_vec(),
        )]);
        let migrated = plan_connect_client_apply(&input, &environment, &legacy_stravia_only)
            .expect("migrated legacy patch plan");
        let migrated_doc: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&migrated, "cordis.patch.yml"))
                .expect("migrated patch YAML");
        let migrated_entries = migrated_doc.as_array().expect("migrated sequence");
        assert_eq!(migrated_entries.len(), 2);
        assert_eq!(migrated_entries[0]["id"], "agent-default-model");
        assert_eq!(migrated_entries[1]["insert"][0]["id"], "llm-pi-ai-stravia");

        // 旧版 `id: llm-pi-ai` 同时包含其它 provider 时，只移除旧 `stravia`、保留其它 provider。
        let legacy_shared = BTreeMap::from([(
            patch_path.clone(),
            b"- id: llm-pi-ai\n  name: '@deepseek-ai/dsh-llm-pi-ai'\n  config:\n    providers:\n      other:\n        displayName: Other\n      stravia:\n        api: openai-responses\n        baseURL: http://old/v1\n"
                .to_vec(),
        )]);
        let migrated_shared = plan_connect_client_apply(&input, &environment, &legacy_shared)
            .expect("migrated shared legacy patch plan");
        let migrated_shared_doc: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&migrated_shared, "cordis.patch.yml"))
                .expect("migrated shared YAML");
        let migrated_shared_entries = migrated_shared_doc.as_array().expect("sequence");
        assert_eq!(migrated_shared_entries.len(), 2);
        assert_eq!(migrated_shared_entries[0]["id"], "llm-pi-ai");
        assert_eq!(
            migrated_shared_entries[0]["config"]["providers"]["other"]["displayName"],
            "Other"
        );
        assert!(
            migrated_shared_entries[0]["config"]["providers"]
                .get("stravia")
                .is_none()
        );
        assert_eq!(
            migrated_shared_entries[1]["insert"][0]["id"],
            "llm-pi-ai-stravia"
        );

        let mapping_existing = BTreeMap::from([(
            patch_path.clone(),
            b"llm-pi-ai:\n  providers:\n    other:\n      displayName: Other\n".to_vec(),
        )]);
        let err = plan_connect_client_apply(&input, &environment, &mapping_existing)
            .expect_err("mapping YAML must be rejected for cordis.patch.yml");
        assert_eq!(err.code, "parse_error");
        assert_eq!(err.path, Some(patch_path.display().to_string()));

        let scalar_item_existing = BTreeMap::from([(patch_path.clone(), b"- invalid\n".to_vec())]);
        let err = plan_connect_client_apply(&input, &environment, &scalar_item_existing)
            .expect_err("non-mapping patch item must be rejected");
        assert_eq!(err.code, "parse_error");
    }
}
