use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::extension::{self, conflict};
use super::support::{
    ConfigPaths, configured_root, error, input_modalities, insert_optional_context, json_plan,
    parse_json, upsert_json_path,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan, ConnectClientModel,
    PlannedConnectClientFile,
};

const EXTENSION: &str = concat!(
    include_str!("omp-tools.js"),
    "\n",
    include_str!("catalog.js"),
    "\n",
    include_str!("pi.js")
);

fn resolve_root(paths: &ConfigPaths<'_>) -> Result<PathBuf, ConnectClientApplyError> {
    let [root] = paths.resolve(["~/.pi/agent"], |environment| {
        Ok([configured_root(
            environment,
            "PI_CODING_AGENT_DIR",
            ".pi/agent",
        )?])
    })?;
    Ok(root)
}

fn legacy_model_entry(
    model: &ConnectClientModel,
    transparent_image_input_enabled: bool,
) -> JsonValue {
    let reasoning = model
        .supported_thinking_levels
        .iter()
        .any(|level| level != "off");
    let modalities = input_modalities(model, transparent_image_input_enabled);
    let mut value = JsonMap::from_iter([
        ("id".to_owned(), json!(model.model_id)),
        ("name".to_owned(), json!(model.display_name)),
        ("reasoning".to_owned(), json!(reasoning)),
        ("input".to_owned(), json!(modalities)),
    ]);
    value.insert("maxTokens".into(), json!(model.output_limit()));
    insert_optional_context(&mut value, model, "contextWindow");
    JsonValue::Object(value)
}

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let path = paths.join(&resolve_root(paths)?, "models.json");
    let mut document = parse_json(&path, existing_files.get(&path), false)?;
    let models = input
        .models
        .iter()
        .map(|model| legacy_model_entry(model, input.transparent_image_input_enabled))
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

/// Plans installation or refresh of the Stravia pi extension (`extensions/stravia.js` and
/// `stravia.json`) under the user's pi agent directory, conservatively migrating an unmodified
/// legacy `providers.stravia` entry out of `models.json` when present.
pub(super) fn plugin(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let root = resolve_root(paths)?;
    let legacy = root.join("models.json");
    let mut plan = extension::plan(
        input,
        paths,
        existing,
        root,
        &[("extensions/stravia.js", EXTENSION)],
        None,
    )?;
    if input.omp.is_some()
        && let Some(bytes) = migrate(&legacy, existing.get(&legacy), input)?
    {
        write!(
            plan.preview,
            "\n\n# {}\n- providers.stravia",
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
    // JSON diagnostics can quote source lines, including other providers' secrets.
    let mut document = parse_json(path, Some(bytes), false)
        .map_err(|_| error("parse_error", "Cannot parse pi models", Some(path)))?;
    if !extension::take_static_provider(&mut document, path, input, || {
        input
            .models
            .iter()
            .map(|model| legacy_model_entry(model, input.transparent_image_input_enabled))
            .collect()
    })? {
        return Ok(None);
    }
    serde_json::to_vec_pretty(&document)
        .map(Some)
        .map_err(|_| conflict(path))
}
