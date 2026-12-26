use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::extension::{self, conflict};
use super::support::{
    ConfigPaths, configured_root, ensure_json_array_field, ensure_json_object_field, error,
    input_modalities, insert_optional_context, json_plan, parse_json, upsert_json_path, user_home,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

const ASSETS: &[(&str, &str)] = &[
    (
        "extensions/stravia/index.js",
        concat!(
            include_str!("omp-tools.js"),
            "\n",
            include_str!("catalog.js"),
            "\n",
            include_str!("openclaw-tools.js"),
            "\n",
            include_str!("openclaw.js")
        ),
    ),
    (
        "extensions/stravia/openclaw.plugin.json",
        include_str!("openclaw.plugin.json"),
    ),
    (
        "extensions/stravia/package.json",
        include_str!("openclaw.package.json"),
    ),
];

fn resolve_root(paths: &ConfigPaths<'_>) -> Result<PathBuf, ConnectClientApplyError> {
    let [root] = paths.resolve(["~/.openclaw"], |env| {
        Ok([configured_root(env, "OPENCLAW_STATE_DIR", ".openclaw")?])
    })?;
    Ok(root)
}

// OpenClaw 的发现器要求声明凭据。custom-local 是内置非密钥标记，
// 实际凭据只由 authScope: plugin 的 resolveSyntheticAuth 提供。
fn plugin_provider(host: &str) -> JsonValue {
    json!({
        "baseUrl": format!("{}/v1", host.trim_end_matches('/')),
        "api": "openai-responses",
        "apiKey": "custom-local",
        "models": [],
    })
}

pub(super) fn plugin(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let root = resolve_root(paths)?;
    let native = if input.omp.is_some() || matches!(paths, ConfigPaths::Inspect(_)) {
        // 显式选择用户目录下的插件，避免工作区内的同名插件抢先加载。
        let source = match paths {
            ConfigPaths::Local(env) | ConfigPaths::Inspect(env)
                if !user_home(env).is_ok_and(|home| root == home.join(".openclaw")) =>
            {
                paths
                    .join(&root, "extensions/stravia")
                    .display()
                    .to_string()
            }
            _ => "~/.openclaw/extensions/stravia".to_owned(),
        };
        let path = paths.join(&root, "openclaw.json");
        let mut document = parse_json(&path, existing.get(&path), true).map_err(|_| {
            error(
                "parse_error",
                "Cannot parse OpenClaw configuration",
                Some(&path),
            )
        })?;
        // 不展开外部配置：无法确认合并后的静态供应商归属和插件策略时不改写。
        for pointer in [
            "",
            "/models",
            "/models/providers",
            "/plugins",
            "/plugins/load",
            "/plugins/entries",
            "/plugins/entries/stravia",
        ] {
            if document
                .pointer(pointer)
                .is_some_and(|value| value.get("$include").is_some())
            {
                return Err(error(
                    "merge_error",
                    "Merge the Stravia plugin into the included OpenClaw configuration manually",
                    Some(&path),
                ));
            }
        }
        let provider = plugin_provider(&input.host);
        let mut migrated = false;
        if let Some(models) = document.get_mut("models") {
            if !models.is_object() || models["mode"] == "replace" && !input.models.is_empty() {
                return Err(error(
                    "merge_error",
                    "OpenClaw needs model catalog merging for dynamic Stravia models",
                    Some(&path),
                ));
            }
            let current = &models["providers"]["stravia"];
            if current != &provider && current["models"].as_array().is_some_and(Vec::is_empty) {
                let config = paths.join(&root, "stravia.json");
                let bytes = existing.get(&config).ok_or_else(|| conflict(&path))?;
                if current != &plugin_provider(&extension::installed_host(&config, bytes)?) {
                    return Err(conflict(&path));
                }
            } else if current != &provider {
                migrated =
                    extension::take_static_provider(models, &path, input, || legacy_models(input))?;
            }
        }
        upsert_json_path(
            &mut document,
            &["models", "providers", "stravia"],
            provider.clone(),
            &path,
        )?;
        register_plugin(&mut document, &path, &source)?;
        let patch = json!({
            "models": {"providers": {"stravia": provider}},
            "plugins": {"entries": {"stravia": {"enabled": true}}, "load": {"paths": [source]}}
        });
        let mut native = json_plan(path, document, patch)?;
        if migrated {
            write!(native.preview, "\n- models.providers.stravia (static)")
                .expect("write to string");
        }
        Some(native)
    } else {
        None
    };
    extension::plan(input, paths, existing, root, ASSETS, native)
}

fn register_plugin(
    document: &mut JsonValue,
    path: &Path,
    source: &str,
) -> Result<(), ConnectClientApplyError> {
    let plugins = ensure_json_object_field(document, "plugins", path)?;
    let ids = |key: &str| match plugins.get(key) {
        None => Ok(&[][..]),
        Some(JsonValue::Array(ids)) if ids.iter().all(JsonValue::is_string) => Ok(ids.as_slice()),
        _ => Err(conflict(path)),
    };
    let allow = ids("allow")?;
    if plugins["enabled"] == false
        || plugins["entries"]["stravia"]["enabled"] == false
        || ids("deny")?.iter().any(|id| id == "stravia")
        || !allow.is_empty() && !allow.iter().any(|id| id == "stravia")
    {
        return Err(error(
            "merge_error",
            "OpenClaw plugin policy does not permit Stravia. Review your plugin settings before installing.",
            Some(path),
        ));
    }
    let entries = ensure_json_object_field(plugins, "entries", path)?;
    let entry = ensure_json_object_field(entries, "stravia", path)?;
    if entry.get("enabled").is_some_and(|value| value != true) {
        return Err(conflict(path));
    }
    entry["enabled"] = json!(true);
    let load = ensure_json_object_field(plugins, "load", path)?;
    let sources = ensure_json_array_field(load, "paths", path)?;
    if !sources.iter().any(|value| value == source) {
        sources.insert(0, json!(source));
    }
    Ok(())
}

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let path = paths.join(&resolve_root(paths)?, "openclaw.json");
    let mut document = parse_json(&path, existing_files.get(&path), true)?;
    let provider = json!({
        "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
        "apiKey": input.api_key,
        "api": "openai-responses",
        "models": legacy_models(input),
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

fn legacy_models(input: &ConnectClientApplyInput) -> Vec<JsonValue> {
    input
        .models
        .iter()
        .map(|model| {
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
                    json!(input_modalities(
                        model,
                        input.transparent_image_input_enabled
                    )),
                ),
                // 开启自定义 Responses Provider 的增量续接（`store: true` + `previous_response_id`）；
                // OpenClaw 的 Responses WebSocket 仅限官方 `api.openai.com`，因此自定义网关走 HTTP 续接。
                (
                    "compat".to_owned(),
                    json!({ "supportsResponsesContinuation": true }),
                ),
            ]);
            value.insert("maxTokens".into(), json!(model.output_limit()));
            insert_optional_context(&mut value, model, "contextWindow");
            JsonValue::Object(value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{ConnectClientId, OmpOptions, plan_connect_client_apply};

    #[test]
    fn reinstall_changes_only_a_verified_plugin_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let env = environment(home.path());
        let mut input = standard_input(ConnectClientId::Openclaw);
        input.omp = Some(OmpOptions {
            web_search: false,
            image_generation: false,
            compaction_model: None,
        });
        let installed = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let mut files: BTreeMap<_, _> = installed
            .files
            .into_iter()
            .map(|file| (PathBuf::from(file.path), file.bytes))
            .collect();
        input.host = "http://127.0.0.1:7666".into();
        let plan = plan_connect_client_apply(&input, &env, &files).unwrap();
        let native: JsonValue =
            serde_json::from_str(&planned_text(&plan, "openclaw.json")).unwrap();
        let provider = &native["models"]["providers"]["stravia"];
        assert_eq!(provider["baseUrl"], "http://127.0.0.1:7666/v1");
        assert!(!planned_text(&plan, "openclaw.json").contains(&input.api_key));
        let path = home.path().join(".openclaw").join("openclaw.json");
        let mut other = native;
        other["models"]["providers"]["stravia"]["baseUrl"] = json!("https://other.invalid/v1");
        files.insert(path, serde_json::to_vec(&other).unwrap());
        assert_eq!(
            plan_connect_client_apply(&input, &env, &files)
                .unwrap_err()
                .code,
            "merge_error"
        );
    }

    #[test]
    fn plugin_migrates_only_its_provider_and_preserves_agent_and_plugin_choices() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("private-state");
        let mut env = environment(home.path());
        env.insert("OPENCLAW_STATE_DIR".into(), root.display().to_string());
        let path = root.join("openclaw.json");
        let mut input = standard_input(ConnectClientId::Openclaw);
        let legacy = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let mut original: JsonValue =
            serde_json::from_str(&planned_text(&legacy, "openclaw.json")).unwrap();
        original["models"]["providers"]["other"] = json!({"apiKey": "private-other"});
        original["agents"] =
            json!({"defaults": {"model": "other/main", "compaction": {"model": "other/summary"}}});
        original["plugins"] =
            json!({"allow": ["other", "stravia"], "load": {"paths": ["~/other"]}});
        input.models.push(model("new-model", "New model"));
        input.omp = Some(OmpOptions {
            web_search: false,
            image_generation: true,
            compaction_model: None,
        });
        let migrate = |doc: &JsonValue| {
            let json5 = format!("// existing configuration\n{doc}");
            plan_connect_client_apply(
                &input,
                &env,
                &BTreeMap::from([(path.clone(), json5.into_bytes())]),
            )
        };
        let installed = migrate(&original).unwrap();
        assert!(installed.preview.contains("- models.providers.stravia"));
        assert!(!installed.preview.contains("private-other"));
        let text = planned_text(&installed, "openclaw.json");
        assert!(!text.contains(&input.api_key));
        let merged: JsonValue = serde_json::from_str(&text).unwrap();
        assert_eq!(
            merged["models"]["providers"]["other"],
            json!({"apiKey": "private-other"})
        );
        assert_eq!(
            merged["models"]["providers"]["stravia"]["models"],
            json!([])
        );
        assert_eq!(merged["agents"], original["agents"]);
        assert_eq!(merged["plugins"]["allow"], original["plugins"]["allow"]);
        assert_eq!(
            merged["plugins"]["load"]["paths"],
            json!([root.join("extensions").join("stravia"), "~/other"])
        );
        assert_eq!(
            planned_text(&migrate(&merged).unwrap(), "openclaw.json"),
            text
        );
        original["models"]["providers"]["stravia"]["models"][0]["contextWindow"] = json!(512);
        assert_eq!(migrate(&original).unwrap_err().code, "merge_error");
        for restricted in [
            json!({"plugins": {"enabled": false}}),
            json!({"plugins": {"deny": ["stravia"]}}),
            json!({"plugins": {"allow": ["other"]}}),
            json!({"plugins": {"entries": {"stravia": {"enabled": false}}}}),
            json!({"plugins": {"$include": "./private-plugins.json5"}}),
            json!({"models": {"mode": "replace"}}),
        ] {
            assert_eq!(migrate(&restricted).unwrap_err().code, "merge_error");
        }
    }
}
