use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, configured_root, merge_dotenv, parse_yaml, serialize_yaml, upsert_json_path,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    PlannedConnectClientFile,
};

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
    let model_entries = JsonMap::from_iter(input.models.iter().map(|model| {
        let mut value = JsonMap::from_iter([(
            "supports_vision".to_owned(),
            json!(input.transparent_image_input_enabled || model.supports_image_input),
        )]);
        if let Some(context_window) = model.context_window {
            value.insert("context_length".to_owned(), json!(context_window));
        }
        (model.model_id.clone(), JsonValue::Object(value))
    }));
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
