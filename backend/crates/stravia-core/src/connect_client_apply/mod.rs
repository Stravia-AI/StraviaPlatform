//! Pure planning for incremental Connect Client Global Config updates.

mod antigravity;
mod claude;
mod codex;
mod deepseek_harness;
mod extension;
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
pub(crate) use support::input_modalities;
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
    pub max_output_tokens: Option<u32>,
}

impl ConnectClientModel {
    pub(crate) fn effective_max_output_tokens(&self) -> Option<u32> {
        stravia_runtime_contract::protocol::ir::clamp_max_output_tokens(
            self.max_output_tokens,
            self.context_window,
        )
    }

    fn output_limit(&self) -> u32 {
        stravia_runtime_contract::protocol::ir::default_max_output_tokens(
            self.max_output_tokens,
            self.context_window,
        )
    }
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
            max_output_tokens: stravia_runtime_contract::protocol::ir::clamp_max_output_tokens(
                route.max_output_tokens,
                route.context_window,
            ),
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

/// 扩展工具与压缩偏好。只有 OMP、Pi 和 dsh 可指定压缩模型，否则规划时返回 invalid_input。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OmpOptions {
    pub web_search: bool,
    #[serde(default)]
    pub image_generation: bool,
    pub compaction_model: Option<String>,
}

/// 本机安装和便携预览的选择。客户端扩展可独立于对话模型接入工具。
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

impl ConnectClientApplyInput {
    /// 显式工具选择或无模型的桌面升级请求走扩展安装；旧客户端的静态模型请求仍只写配置。
    /// 调用方须在使用模型列表前以接入密钥重新校验扩展选择。
    pub fn uses_extension(&self) -> bool {
        self.supports_extension()
            && (matches!(self.tool, ConnectClientId::Omp)
                || self.omp.is_some()
                || self.models.is_empty())
    }

    fn supports_extension(&self) -> bool {
        matches!(
            self.tool,
            ConnectClientId::Omp
                | ConnectClientId::DeepseekHarness
                | ConnectClientId::Pi
                | ConnectClientId::Opencode
                | ConnectClientId::Openclaw
                | ConnectClientId::HermesAgent
        )
    }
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
    let plan = plan_client_config(input, ConfigPaths::Inspect(environment), &BTreeMap::new())?;
    let mut targets: Vec<(PathBuf, PathBuf)> = plan
        .files
        .into_iter()
        .map(|file| (file.root.into(), file.path.into()))
        .collect();
    // 即使新安装不写旧版模型文件，也要先检查其中是否存在同名静态提供方。
    if input.uses_extension() {
        let legacy = match input.tool {
            ConnectClientId::Omp => Some("models.yml"),
            ConnectClientId::Pi => Some("models.json"),
            ConnectClientId::Opencode => Some("opencode.json"),
            _ => None,
        };
        if let Some(name) = legacy {
            let (root, config) = targets
                .iter()
                .find(|(_, path)| path.ends_with("stravia.json"))
                .expect("extension configuration");
            let path = config.with_file_name(name);
            if !targets.iter().any(|(_, target)| *target == path) {
                targets.push((root.clone(), path));
            }
        }
    }
    Ok(targets)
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

/// Replace every occurrence in the credential-bearing file, without adding a newline.
pub const AGENT_KEY_PLACEHOLDER: &str = "__STRAVIA_API_KEY__";

/// Plans a fresh installation as (portable configuration templates, key-free plugin assets).
/// The caller must supply a nonempty printable ASCII key without quotes, backslashes or the
/// placeholder. Returns a planning error for legacy modes, invalid selections or ambiguous
/// templates. Does not inspect or write local files.
pub fn agent_connect_client_files(
    input: &ConnectClientApplyInput,
) -> Result<(Vec<ConnectClientDownload>, Vec<ConnectClientDownload>), ConnectClientApplyError> {
    if input.supports_extension() != input.omp.is_some() {
        return Err(error("invalid_input", "Invalid installation mode", None));
    }
    let plan = plan_client_config(input, ConfigPaths::Agent, &BTreeMap::new())?;
    let mut configs = Vec::with_capacity(plan.files.len());
    // Workbuddy stores one credential per model in the same file.
    let expected = if matches!(input.tool, ConnectClientId::Workbuddy) {
        input
            .models
            .iter()
            .filter(|model| !excluded_from_client_config(model))
            .count()
    } else {
        1
    };
    let mut slots = 0;
    for file in plan.files {
        let mut content = String::from_utf8(file.bytes).expect("UTF-8 client configuration");
        slots += content.matches(AGENT_KEY_PLACEHOLDER).count();
        // A plain YAML scalar would turn e.g. a numeric key into a number after substitution.
        if matches!(input.tool, ConnectClientId::Trae)
            && let Some(index) = content.find(AGENT_KEY_PLACEHOLDER)
            && content[..index].ends_with(": ")
        {
            content.insert(index + AGENT_KEY_PLACEHOLDER.len(), '"');
            content.insert(index, '"');
        }
        configs.push(ConnectClientDownload {
            path: file.path,
            content,
        });
    }
    if slots != expected {
        return Err(error(
            "invalid_input",
            "Ambiguous API key placeholder",
            None,
        ));
    }
    Ok((configs, plan.downloads))
}

fn excluded_from_client_config(model: &ConnectClientModel) -> bool {
    use crate::db::models::RoutePurpose;
    model
        .purpose
        .is_some_and(|purpose| purpose == RoutePurpose::WebSearch || purpose.is_text_retrieval())
}

fn plan_client_config(
    input: &ConnectClientApplyInput,
    paths: ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let extension = input.uses_extension();
    let mut filtered_input;
    let template = !extension && matches!(paths, ConfigPaths::Agent);
    let input = if template || input.models.iter().any(excluded_from_client_config) {
        filtered_input = input.clone();
        filtered_input
            .models
            .retain(|model| !excluded_from_client_config(model));
        if template {
            AGENT_KEY_PLACEHOLDER.clone_into(&mut filtered_input.api_key);
        }
        &filtered_input
    } else {
        input
    };
    if !extension && input.models.is_empty() {
        return Err(error(
            "invalid_input",
            "At least one authorized model is required",
            None,
        ));
    }

    match input.tool {
        ConnectClientId::CodexCli => codex::plan(input, &paths, existing_files),
        ConnectClientId::ClaudeCode => claude::plan(input, &paths, existing_files),
        ConnectClientId::Opencode if extension => opencode::plugin(input, &paths, existing_files),
        ConnectClientId::Openclaw if extension => openclaw::plugin(input, &paths, existing_files),
        ConnectClientId::HermesAgent if extension => hermes::plugin(input, &paths, existing_files),
        ConnectClientId::DeepseekHarness if extension => {
            deepseek_harness::plugin(input, &paths, existing_files)
        }
        ConnectClientId::Pi if extension => pi::plugin(input, &paths, existing_files),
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
