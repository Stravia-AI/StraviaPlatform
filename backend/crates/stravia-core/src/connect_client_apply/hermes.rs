use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::extension;
use super::support::{
    ConfigPaths, configured_root, ensure_json_array_field, ensure_json_object_field, error,
    merge_dotenv, parse_yaml, serialize_yaml, upsert_json_path,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    PlannedConnectClientFile,
};

const ASSETS: &[(&str, &str)] = &[
    (
        "plugins/stravia/__init__.py",
        concat!(
            include_str!("hermes_common.py"),
            "\n",
            include_str!("hermes_tools.py")
        ),
    ),
    (
        "plugins/stravia/plugin.yaml",
        include_str!("hermes_tools_plugin.yaml"),
    ),
    (
        "plugins/model-providers/stravia/__init__.py",
        concat!(
            include_str!("hermes_common.py"),
            "\n",
            include_str!("hermes_provider.py")
        ),
    ),
    (
        "plugins/model-providers/stravia/plugin.yaml",
        include_str!("hermes_provider_plugin.yaml"),
    ),
];

const DISABLED_NAMES: &[&str] = &["stravia", "stravia-provider", "model-providers/stravia"];

fn model_entries(input: &ConnectClientApplyInput) -> JsonMap<String, JsonValue> {
    JsonMap::from_iter(input.models.iter().map(|model| {
        let mut value = JsonMap::from_iter([(
            "supports_vision".to_owned(),
            json!(input.transparent_image_input_enabled || model.supports_image_input),
        )]);
        if let Some(context_window) = model.context_window {
            value.insert("context_length".to_owned(), json!(context_window));
        }
        (model.model_id.clone(), JsonValue::Object(value))
    }))
}

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [config_path, environment_path] =
        paths.resolve(["~/.hermes/config.yaml", "~/.hermes/.env"], |environment| {
            let root = configured_root(environment, "HERMES_HOME", ".hermes")?;
            Ok([root.join("config.yaml"), root.join(".env")])
        })?;
    let mut document = parse_yaml(&config_path, existing_files.get(&config_path))?;
    let model_entries = model_entries(input);
    let provider = json!({
        "api": format!("{}/v1", input.host.trim_end_matches('/')),
        "key_env": "STRAVIA_API_KEY",
        "transport": "codex_responses",
        "discover_models": false,
        "models": model_entries,
    });
    upsert_json_path(
        &mut document,
        &["providers", "stravia"],
        provider.clone(),
        &config_path,
    )?;
    upsert_json_path(
        &mut document,
        &["model", "provider"],
        json!("stravia"),
        &config_path,
    )?;
    let config_bytes = serialize_yaml(&config_path, &document)?;
    let environment_bytes = merge_dotenv(
        &environment_path,
        existing_files.get(&environment_path),
        "STRAVIA_API_KEY",
        &input.api_key,
    )?;
    let config_preview = serialize_yaml(
        &config_path,
        &json!({
            "providers": { "stravia": provider },
            "model": { "provider": "stravia" },
        }),
    )?;
    let paths = vec![
        environment_path.display().to_string(),
        config_path.display().to_string(),
    ];
    let root = config_path
        .parent()
        .expect("global config path has a parent")
        .display()
        .to_string();
    Ok(ConnectClientApplyPlan {
        downloads: Vec::new(),
        preview: format!(
            "# {}\nSTRAVIA_API_KEY={}\n\n# {}\n{}",
            paths[0],
            input.api_key,
            paths[1],
            String::from_utf8(config_preview).expect("YAML serializer emits UTF-8")
        ),
        files: vec![
            PlannedConnectClientFile {
                path: paths[0].clone(),
                bytes: environment_bytes,
                root: root.clone(),
            },
            PlannedConnectClientFile {
                path: paths[1].clone(),
                bytes: config_bytes,
                root,
            },
        ],
        paths,
    })
}

/// Hermes 独立发现模型提供方，工具插件则需要显式启用。
pub(super) fn plugin(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [root, config_path] =
        paths.resolve(["~/.hermes", "~/.hermes/config.yaml"], |environment| {
            let root = configured_root(environment, "HERMES_HOME", ".hermes")?;
            Ok([root.clone(), root.join("config.yaml")])
        })?;
    let refresh = input.omp.is_none() && !matches!(paths, ConfigPaths::Inspect(_));
    let native = plan_native_config(input, &root, &config_path, existing, refresh)?;
    extension::plan(input, paths, existing, root, ASSETS, native)
}

fn plan_native_config(
    input: &ConnectClientApplyInput,
    root: &Path,
    config_path: &Path,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
    refresh: bool,
) -> Result<Option<ConnectClientApplyPlan>, ConnectClientApplyError> {
    // 只认领与旧版生成记录完全一致的路由。extension::plan 会在返回计划前核验原文件摘要。
    let previous = existing
        .get(&root.join("stravia.json"))
        .map(|bytes| serde_json::from_slice::<JsonValue>(bytes))
        .transpose()
        .map_err(|_| extension::conflict(&root.join("stravia.json")))?;
    let previous_model = previous
        .as_ref()
        .and_then(|value| value["compactionModel"].as_str());
    if refresh && previous_model.is_none() {
        return Ok(None);
    }
    // YAML parse diagnostics can quote unrelated lines (including other providers' secrets).
    let mut document = parse_yaml(config_path, existing.get(config_path)).map_err(|_| {
        error(
            "parse_error",
            "Cannot parse Hermes config.yaml",
            Some(config_path),
        )
    })?;

    let config_path_str = config_path.display().to_string();
    let mut preview = format!("# {config_path_str}");
    if !refresh {
        enable_plugin(&mut document, config_path)?;
        let config_preview = serialize_yaml(
            config_path,
            &json!({ "plugins": { "enabled": ["stravia"] } }),
        )?;
        write!(
            preview,
            "\n{}",
            String::from_utf8(config_preview).expect("YAML serializer emits UTF-8")
        )
        .expect("write to string");
        if migrate_legacy_provider(&mut document, input, config_path)? {
            write!(preview, "\n- providers.stravia").expect("write to string");
        }
    }
    if let Some(model) = previous_model
        && let Some(auxiliary) = document
            .get_mut("auxiliary")
            .and_then(JsonValue::as_object_mut)
        && auxiliary.get("compression") == Some(&json!({ "provider": "stravia", "model": model }))
    {
        auxiliary.remove("compression");
        if auxiliary.is_empty() {
            document
                .as_object_mut()
                .expect("config object")
                .remove("auxiliary");
        }
        write!(preview, "\n- auxiliary.compression").expect("write to string");
    } else if refresh {
        return Ok(None);
    }

    Ok(Some(ConnectClientApplyPlan {
        downloads: Vec::new(),
        paths: vec![config_path_str.clone()],
        preview,
        files: vec![PlannedConnectClientFile {
            path: config_path_str,
            bytes: serialize_yaml(config_path, &document)?,
            root: root.display().to_string(),
        }],
    }))
}

fn enable_plugin(
    document: &mut JsonValue,
    config_path: &Path,
) -> Result<(), ConnectClientApplyError> {
    if let Some(disabled) = document
        .get("plugins")
        .and_then(|plugins| plugins.get("disabled"))
    {
        let disabled = disabled
            .as_array()
            .ok_or_else(|| extension::conflict(config_path))?;
        if disabled.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|name| DISABLED_NAMES.contains(&name))
        }) {
            return Err(extension::conflict(config_path));
        }
    }
    let plugins = ensure_json_object_field(document, "plugins", config_path)?;
    let enabled = ensure_json_array_field(plugins, "enabled", config_path)?;
    if !enabled
        .iter()
        .any(|entry| entry.as_str() == Some("stravia"))
    {
        enabled.push(json!("stravia"));
    }
    Ok(())
}

fn migrate_legacy_provider(
    document: &mut JsonValue,
    input: &ConnectClientApplyInput,
    config_path: &Path,
) -> Result<bool, ConnectClientApplyError> {
    let Some(providers_value) = document.get_mut("providers") else {
        return Ok(false);
    };
    let providers = providers_value
        .as_object_mut()
        .ok_or_else(|| extension::conflict(config_path))?;
    let Some(mut provider) = providers.remove("stravia") else {
        return Ok(false);
    };
    let Some(fields) = provider.as_object_mut() else {
        return Err(extension::conflict(config_path));
    };
    let models = fields
        .remove("models")
        .ok_or_else(|| extension::conflict(config_path))?;
    let authorized = model_entries(input);
    if !models.as_object().is_some_and(|entries| {
        !entries.is_empty()
            && entries
                .iter()
                .all(|(id, entry)| authorized.get(id) == Some(entry))
    }) {
        return Err(extension::conflict(config_path));
    }
    if provider
        != json!({
            "api": format!("{}/v1", input.host.trim_end_matches('/')),
            "key_env": "STRAVIA_API_KEY",
            "transport": "codex_responses",
            "discover_models": false,
        })
    {
        return Err(extension::conflict(config_path));
    }
    let providers_empty = providers.is_empty();
    if providers_empty && let Some(root_obj) = document.as_object_mut() {
        root_obj.remove("providers");
    }
    Ok(true)
}
