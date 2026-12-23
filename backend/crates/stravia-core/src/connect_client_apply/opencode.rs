use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::extension::{self, conflict};
use super::support::{
    ConfigPaths, ensure_json_object_field, error, input_modalities, json_plan, output_modalities,
    parse_json, xdg_config_root,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    PlannedConnectClientFile,
};

const PLUGIN: &str = concat!(
    include_str!("omp-tools.js"),
    "\n",
    include_str!("catalog.js"),
    "\n",
    include_str!("opencode.js")
);

pub(super) fn plugin(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [root] = paths.resolve(["~/.config/opencode"], |environment| {
        Ok([xdg_config_root(environment)?.join("opencode")])
    })?;
    let legacy = root.join("opencode.json");
    let mut plan = extension::plan(
        input,
        paths,
        existing,
        root,
        &[("plugins/stravia.js", PLUGIN)],
        None,
    )?;
    if input.omp.is_some()
        && let Some(bytes) = migrate(&legacy, existing.get(&legacy), input)?
    {
        write!(
            plan.preview,
            "\n\n# {}\n- provider.stravia",
            legacy.display()
        )
        .expect("write to string");
        let path = legacy.display().to_string();
        plan.paths.push(path.clone());
        if let Some(root) = plan.files.first().map(|file| file.root.clone()) {
            plan.files
                .push(PlannedConnectClientFile { path, bytes, root });
        }
    }
    Ok(plan)
}

fn migrate(
    path: &Path,
    existing: Option<&Vec<u8>>,
    input: &ConnectClientApplyInput,
) -> Result<Option<Vec<u8>>, ConnectClientApplyError> {
    let Some(bytes) = existing else {
        return Ok(None);
    };
    // JSON diagnostics can quote source slices, including other providers' secrets.
    let mut document = parse_json(path, Some(bytes), false).map_err(|_| {
        error(
            "parse_error",
            "Cannot parse OpenCode configuration",
            Some(path),
        )
    })?;
    let Some(providers) = document.get_mut("provider") else {
        return Ok(None);
    };
    let providers = providers.as_object_mut().ok_or_else(|| conflict(path))?;
    let Some(mut provider) = providers.remove("stravia") else {
        return Ok(None);
    };
    // The legacy writer had no ownership marker. Match every field against the selected
    // instance, key, and authorized catalog before removing the static provider.
    let models = provider
        .as_object_mut()
        .and_then(|fields| fields.remove("models"))
        .ok_or_else(|| conflict(path))?;
    if provider
        != json!({
            "npm": "@ai-sdk/open-responses",
            "options": {
                "name": "stravia",
                "url": format!("{}/v1/responses", input.host.trim_end_matches('/')),
                "apiKey": input.api_key,
            },
        })
    {
        return Err(conflict(path));
    }
    let models = models
        .as_object()
        .filter(|models| !models.is_empty())
        .ok_or_else(|| conflict(path))?;
    let mut authorized = match open_responses_models(input) {
        JsonValue::Object(map) => map,
        _ => unreachable!("open_responses_models returns an object"),
    };
    for (id, model) in models {
        let mut expected = authorized.remove(id).ok_or_else(|| conflict(path))?;
        // 仅兼容旧生成器的两种输出：有窗口时 output=0，无窗口时没有 limit。
        if let Some(source) = input.models.iter().find(|item| item.model_id == *id) {
            match source.context_window {
                Some(context) if model["limit"]["output"] == 0 => {
                    expected["limit"] = json!({"context": context, "output": 0});
                }
                None if model.get("limit").is_none() => {
                    expected
                        .as_object_mut()
                        .expect("generated model")
                        .remove("limit");
                }
                _ => {}
            }
        }
        if expected != *model {
            return Err(conflict(path));
        }
    }
    serde_json::to_vec_pretty(&document)
        .map(Some)
        .map_err(|_| conflict(path))
}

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
    let providers = ensure_json_object_field(&mut document, "provider", &path)?;
    let stravia = ensure_json_object_field(providers, "stravia", &path)?;
    let mut previous = std::mem::replace(stravia, provider.clone());
    // Only carry headers forward on matching models. Replacing the rest of the
    // catalog removes stale models and reasoning defaults when access changes.
    preserve_headers(&mut previous, stravia);
    if let Some(models) = previous
        .get_mut("models")
        .and_then(JsonValue::as_object_mut)
    {
        for (id, old) in models {
            if let Some(current) = stravia["models"].get_mut(id) {
                preserve_headers(old, current);
            }
        }
    }
    json_plan(
        path,
        document,
        json!({ "provider": { "stravia": provider } }),
    )
}

fn preserve_headers(previous: &mut JsonValue, current: &mut JsonValue) {
    if let Some(headers) = previous.get_mut("headers") {
        current["headers"] = headers.take();
    }
    if let Some(headers) = previous.pointer_mut("/options/headers") {
        current["options"]["headers"] = headers.take();
    }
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
        let output = model.output_limit();
        // OpenCode 要求同时提供两项；窗口未知时仅按输出预算保守预留。
        let context = model
            .context_window
            .filter(|n| *n > 0)
            .unwrap_or(u64::from(output));
        value.insert(
            "limit".into(),
            json!({"context": context, "output": output}),
        );
        (model.model_id.clone(), JsonValue::Object(value))
    })))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::{plan, plugin};
    use crate::connect_client_apply::support::ConfigPaths;
    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{ConnectClientId, OmpOptions, preview_connect_client_apply};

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
                serde_json::json!({ "context": 200_000, "output": 64_000 }),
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

    #[test]
    fn plugin_plans_portable_local_and_refresh_without_leaking_credentials() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Opencode);
        input.omp = Some(OmpOptions {
            web_search: true,
            image_generation: true,
            compaction_model: None,
        });
        let portable = plugin(&input, &ConfigPaths::Portable, &BTreeMap::new()).unwrap();
        assert_eq!(
            portable.paths,
            [
                "~/.config/opencode/plugins/stravia.js",
                "~/.config/opencode/stravia.json",
            ]
        );
        assert!(portable.files.is_empty());
        assert!(!portable.preview.contains(&input.api_key));
        assert_eq!(portable.downloads.len(), 2);
        assert!(!portable.downloads[0].content.contains(&input.api_key));

        let local = plugin(&input, &ConfigPaths::Local(&env), &BTreeMap::new()).unwrap();
        assert_eq!(local.files.len(), 2);
        assert_eq!(
            planned_text(&local, "stravia.js"),
            portable.downloads[0].content
        );
        assert_eq!(
            planned_text(&local, "stravia.json"),
            portable.downloads[1].content
        );

        let mut existing: BTreeMap<_, _> = local
            .files
            .iter()
            .map(|file| (PathBuf::from(&file.path), file.bytes.clone()))
            .collect();
        existing.insert(
            temporary.path().join(".config/opencode/opencode.json"),
            br#"{"provider":{"stravia":{"custom":true}}}"#.to_vec(),
        );
        let mut refresh_input = input.clone();
        refresh_input.omp = None;
        refresh_input.models.clear();
        let refreshed = plugin(&refresh_input, &ConfigPaths::Local(&env), &existing).unwrap();
        assert!(
            refreshed
                .paths
                .iter()
                .all(|path| !path.ends_with("opencode.json"))
        );
        let config: Value =
            serde_json::from_str(&planned_text(&refreshed, "stravia.json")).unwrap();
        assert_eq!(config["webSearch"], json!(true));
        assert_eq!(config["imageGeneration"], json!(true));
        assert!(config.get("compactionModel").is_none());
    }

    #[test]
    fn plugin_migrates_matching_legacy_provider_and_rejects_modified_provider() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Opencode);
        let legacy_path = temporary
            .path()
            .join(".config")
            .join("opencode")
            .join("opencode.json");
        let existing_other = serde_json::to_vec_pretty(&json!({
            "model": "other/default",
            "provider": {
                "other": { "options": { "apiKey": "other-secret" } }
            }
        }))
        .unwrap();
        let legacy_plan = plan(
            &input,
            &ConfigPaths::Local(&env),
            &BTreeMap::from([(legacy_path.clone(), existing_other)]),
        )
        .unwrap();
        let legacy_bytes = legacy_plan.files[0].bytes.clone();

        input.omp = Some(OmpOptions {
            web_search: true,
            image_generation: false,
            compaction_model: None,
        });
        // Even an otherwise exact match isn't safe to remove if the user added headers.
        let mut customized: Value = serde_json::from_slice(&legacy_bytes).unwrap();
        customized["provider"]["stravia"]["options"]["headers"] = json!({
            "X-Stravia-Skip-Injection": "web_search.query",
            "X-Workspace": "private-workspace"
        });
        let error = plugin(
            &input,
            &ConfigPaths::Local(&env),
            &BTreeMap::from([(
                legacy_path.clone(),
                serde_json::to_vec(&customized).unwrap(),
            )]),
        )
        .unwrap_err();
        assert_eq!(error.code, "merge_error");
        assert!(!error.message.contains("private-workspace"));

        let migrated = plugin(
            &input,
            &ConfigPaths::Local(&env),
            &BTreeMap::from([(legacy_path.clone(), legacy_bytes)]),
        )
        .unwrap();
        assert!(migrated.preview.contains("- provider.stravia"));
        assert!(!migrated.preview.contains("other-secret"));
        let updated: Value =
            serde_json::from_str(&planned_text(&migrated, "opencode.json")).unwrap();
        assert!(updated["provider"].get("stravia").is_none());
        assert_eq!(
            updated["provider"]["other"]["options"]["apiKey"],
            "other-secret"
        );
        assert_eq!(updated["model"], "other/default");

        let tampered = serde_json::to_vec_pretty(&json!({
            "provider": {
                "stravia": {
                    "npm": "@ai-sdk/open-responses",
                    "options": { "name": "stravia", "url": "https://other.example/v1/responses", "apiKey": input.api_key },
                    "models": { "route-one": {} }
                }
            }
        }))
        .unwrap();
        let err = plugin(
            &input,
            &ConfigPaths::Local(&env),
            &BTreeMap::from([(legacy_path, tampered)]),
        )
        .unwrap_err();
        assert_eq!(err.code, "merge_error");
    }
}
