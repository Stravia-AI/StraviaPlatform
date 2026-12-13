//! Pure planning for incremental Connect Client Global Config updates.

mod antigravity;
mod claude;
mod codex;
mod deepseek_harness;
mod hermes;
mod omp;
mod omp_catalog;
mod openclaw;
mod opencode;
mod pi;
mod support;
#[cfg(test)]
mod tests;
mod trae;
mod workbuddy;
mod zcode;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use antigravity::antigravity_catalog;
pub use codex::codex_catalog;
pub use omp_catalog::omp_catalog;
use support::{ConfigPaths, error};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectClientId {
    CodexCli,
    ClaudeCode,
    Opencode,
    Openclaw,
    HermesAgent,
    Trae,
    Workbuddy,
    Zcode,
    DeepseekHarness,
    Pi,
    Omp,
    Antigravity,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectClientModel {
    pub model_id: String,
    pub display_name: String,
    pub purpose: Option<crate::db::models::RoutePurpose>,
    #[serde(default)]
    pub supported_thinking_levels: Vec<String>,
    pub default_thinking_level: Option<String>,
    #[serde(default)]
    pub supports_image_input: bool,
    #[serde(default)]
    pub supports_remote_compaction: bool,
    pub context_window: Option<u64>,
}

/// 与管理面 `defineClientModel` 保持同一映射：Route 投影为 Connect Client 的模型定义。
impl From<&crate::db::models::RouteConfig> for ConnectClientModel {
    fn from(route: &crate::db::models::RouteConfig) -> Self {
        Self {
            model_id: route.model_id.as_str().to_owned(),
            display_name: route.effective_display_name().to_owned(),
            purpose: route.purpose,
            supported_thinking_levels: route
                .supported_thinking_levels
                .iter()
                .map(|level| level.as_str().to_owned())
                .collect(),
            default_thinking_level: route.default_thinking_level.clone(),
            supports_image_input: route.supports_image_input,
            supports_remote_compaction: route.supports_remote_compaction,
            context_window: route.context_window,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeModelMappings {
    pub default_model: String,
    pub haiku_model: String,
    pub sonnet_model: String,
    pub opus_model: String,
}

/// Independent tool and compaction selections. Missing route IDs leave omp's defaults intact.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OmpOptions {
    pub web_search: bool,
    #[serde(default)]
    pub image_generation: bool,
    pub compaction_model: Option<String>,
}

/// User selections for a local plan or portable preview. Only omp supports tools without chat.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectClientApplyInput {
    pub tool: ConnectClientId,
    pub host: String,
    pub api_key: String,
    pub models: Vec<ConnectClientModel>,
    #[serde(default)]
    pub transparent_image_input_enabled: bool,
    pub mappings: Option<ClaudeModelMappings>,
    pub omp: Option<OmpOptions>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedConnectClientFile {
    pub path: String,
    #[serde(skip)]
    pub bytes: Vec<u8>,
    #[serde(skip)]
    pub root: String,
}

/// A complete UTF-8 file with a portable user-relative destination for manual installation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectClientDownload {
    pub path: String,
    pub content: String,
}

/// Preview and portable downloads (which may contain credentials), plus local writes for Desktop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectClientApplyPlan {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub downloads: Vec<ConnectClientDownload>,
    pub paths: Vec<String>,
    pub preview: String,
    #[serde(skip)]
    pub files: Vec<PlannedConnectClientFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectClientApplyError {
    pub code: &'static str,
    pub message: String,
    pub path: Option<String>,
}

/// Resolves all (global directory, file) pairs Desktop must inspect before planning.
/// Includes migration-only files even when a fresh install would not write them.
/// Returns a planning error for invalid inputs or unavailable user directories.
pub fn connect_client_targets(
    input: &ConnectClientApplyInput,
    environment: &BTreeMap<String, String>,
) -> Result<Vec<(PathBuf, PathBuf)>, ConnectClientApplyError> {
    if matches!(input.tool, ConnectClientId::Omp) {
        let [root, extension, config, legacy] = omp::targets(&ConfigPaths::Local(environment))?;
        return Ok(vec![
            (root.clone(), extension),
            (root.clone(), config),
            (root, legacy),
        ]);
    }
    Ok(
        plan_connect_client_apply(input, environment, &BTreeMap::new())?
            .files
            .into_iter()
            .map(|file| (file.root.into(), file.path.into()))
            .collect(),
    )
}

/// Plans incremental writes from Desktop's environment and a snapshot of all existing targets.
/// Invalid input, unrecognized managed files or merge conflicts return errors without writes.
pub fn plan_connect_client_apply(
    input: &ConnectClientApplyInput,
    environment: &BTreeMap<String, String>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    plan_client_config(input, ConfigPaths::Local(environment), existing_files)
}

/// Generates a copyable patch with portable paths, without resolving local directories.
pub fn preview_connect_client_apply(
    input: &ConnectClientApplyInput,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let mut plan = plan_client_config(input, ConfigPaths::Portable, &BTreeMap::new())?;
    plan.files.clear();
    Ok(plan)
}

fn plan_client_config(
    input: &ConnectClientApplyInput,
    paths: ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let mut filtered_input;
    let input = if input
        .models
        .iter()
        .any(|model| model.purpose == Some(crate::db::models::RoutePurpose::WebSearch))
    {
        filtered_input = input.clone();
        filtered_input
            .models
            .retain(|model| model.purpose != Some(crate::db::models::RoutePurpose::WebSearch));
        &filtered_input
    } else {
        input
    };
    if input.models.is_empty() && !matches!(input.tool, ConnectClientId::Omp) {
        return Err(error(
            "invalid_input",
            "At least one authorized model is required",
            None,
        ));
    }

    match input.tool {
        ConnectClientId::CodexCli => codex::plan(input, &paths, existing_files),
        ConnectClientId::ClaudeCode => claude::plan(input, &paths, existing_files),
        ConnectClientId::Opencode => opencode::plan(input, &paths, existing_files),
        ConnectClientId::Openclaw => openclaw::plan(input, &paths, existing_files),
        ConnectClientId::HermesAgent => hermes::plan(input, &paths, existing_files),
        ConnectClientId::Trae => trae::plan(input, &paths, existing_files),
        ConnectClientId::Workbuddy => workbuddy::plan(input, &paths, existing_files),
        ConnectClientId::Zcode => zcode::plan(input, &paths, existing_files),
        ConnectClientId::DeepseekHarness => deepseek_harness::plan(input, &paths, existing_files),
        ConnectClientId::Pi => pi::plan(input, &paths, existing_files),
        ConnectClientId::Omp => omp::plan(input, &paths, existing_files),
        ConnectClientId::Antigravity => antigravity::plan(input, &paths, existing_files),
    }
}
