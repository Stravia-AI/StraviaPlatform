use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::json;

use super::support::{ConfigPaths, parse_yaml, upsert_json_path, xdg_config_root, yaml_plan};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

// TRAE 只接入 Provider 端点，不生成模型条目或输出上限。
pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.config/trae/trae_config.yaml"], |environment| {
        Ok([xdg_config_root(environment)?
            .join("trae")
            .join("trae_config.yaml")])
    })?;
    let mut document = parse_yaml(&path, existing_files.get(&path))?;
    let provider = json!({
        "provider": "openai",
        "api_key": input.api_key,
        "base_url": format!("{}/v1", input.host.trim_end_matches('/')),
    });
    upsert_json_path(
        &mut document,
        &["model_providers", "stravia"],
        provider.clone(),
        &path,
    )?;
    yaml_plan(
        path,
        document,
        json!({ "model_providers": { "stravia": provider } }),
    )
}
