//! 客户端扩展共用同一份配置、归属校验和安装计划。宿主原生配置单独增量合并。
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::support::{ConfigPaths, error, user_home};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    ConnectClientDownload, ConnectClientId, PlannedConnectClientFile,
};
use crate::db::models::RoutePurpose;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    version: u8,
    extension_sha256: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    asset_sha256: BTreeMap<String, String>,
    host: String,
    api_key: String,
    web_search: bool,
    image_generation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated_sha256: Option<String>,
}

fn sha256(bytes: &[u8]) -> String {
    let mut hash = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hash, "{byte:02x}").expect("write to string");
    }
    hash
}

impl Config {
    const VERSION: u8 = 1;

    // Detect manual edits independently of the newly selected key and routes.
    fn update_digest(&mut self) {
        self.generated_sha256 = None;
        let bytes = serde_json::to_vec(&self).expect("serializable extension config");
        self.generated_sha256 = Some(sha256(&bytes));
    }

    fn generated(&mut self) -> String {
        self.update_digest();
        serde_json::to_string_pretty(&self).expect("serializable extension config")
    }

    fn verified(path: &Path, bytes: &[u8]) -> Result<Self, ConnectClientApplyError> {
        let mut config: Self = serde_json::from_slice(bytes).map_err(|_| conflict(path))?;
        if config.version != Self::VERSION
            || config.api_key.starts_with('!')
            || config.generated().as_bytes() != bytes
        {
            return Err(conflict(path));
        }
        Ok(config)
    }
}

pub(super) fn installed_host(path: &Path, bytes: &[u8]) -> Result<String, ConnectClientApplyError> {
    Ok(Config::verified(path, bytes)?.host)
}

pub(super) fn conflict(path: &Path) -> ConnectClientApplyError {
    error(
        "merge_error",
        "Unrecognized or modified Stravia configuration or extension",
        Some(path),
    )
}

/// 旧版静态列表可能只是当前授权目录的子集，不能仅凭名称认领。
/// 每个模型都须匹配原来的完整投影，重复 ID 也视作手工修改。
pub(super) fn take_static_provider(
    document: &mut serde_json::Value,
    path: &Path,
    input: &ConnectClientApplyInput,
    catalog: impl FnOnce() -> Vec<serde_json::Value>,
) -> Result<bool, ConnectClientApplyError> {
    let Some(providers) = document.get_mut("providers") else {
        return Ok(false);
    };
    let providers = providers.as_object_mut().ok_or_else(|| conflict(path))?;
    let Some(mut provider) = providers.remove("stravia") else {
        return Ok(false);
    };
    let models = provider
        .as_object_mut()
        .and_then(|fields| fields.remove("models"))
        .ok_or_else(|| conflict(path))?;
    let mut expected = json!({
        "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
        "apiKey": input.api_key,
        "api": "openai-responses",
    });
    if matches!(input.tool, ConnectClientId::Omp | ConnectClientId::Pi) {
        expected["authHeader"] = json!(true);
    }
    if matches!(input.tool, ConnectClientId::Omp) {
        expected["compat"] = json!({"supportsStrictMode": true, "statefulResponses": true});
    }
    if provider != expected {
        return Err(conflict(path));
    }
    validate_static_models(&models, &catalog(), path)?;
    Ok(true)
}

pub(super) fn validate_static_models(
    models: &serde_json::Value,
    catalog: &[serde_json::Value],
    path: &Path,
) -> Result<(), ConnectClientApplyError> {
    let models = models
        .as_array()
        .filter(|models| !models.is_empty())
        .ok_or_else(|| conflict(path))?;
    let mut authorized: std::collections::HashMap<_, _> = catalog
        .iter()
        .map(|model| (model["id"].as_str().expect("route ID"), model))
        .collect();
    for model in models {
        let id = model["id"].as_str().ok_or_else(|| conflict(path))?;
        // 旧版静态条目没有输出上限。只允许缺少新字段，不接受自定义值。
        let mut expected = authorized.remove(id).ok_or_else(|| conflict(path))?.clone();
        if model.get("maxTokens").is_none() {
            expected
                .as_object_mut()
                .expect("generated model")
                .remove("maxTokens");
        }
        if expected != *model {
            return Err(conflict(path));
        }
    }
    Ok(())
}

// 只允许按 Stravia 会话限定压缩模型的客户端，不能接管其他供应商的对话历史。
fn supports_compaction(tool: ConnectClientId) -> bool {
    matches!(
        tool,
        ConnectClientId::Omp | ConnectClientId::Pi | ConnectClientId::DeepseekHarness
    )
}

fn selected_config(input: &ConnectClientApplyInput) -> Result<Config, ConnectClientApplyError> {
    let host = input.host.trim_end_matches('/');
    let options = input.omp.as_ref();
    let web_search = options.is_some_and(|options| options.web_search);
    let image_generation = options.is_some_and(|options| options.image_generation);
    let compaction = options.and_then(|options| options.compaction_model.as_deref());
    if compaction.is_some() && !supports_compaction(input.tool) {
        return Err(error(
            "invalid_input",
            "This client does not support a per-provider compaction model",
            None,
        ));
    }
    let mut chats = input.models.iter().filter(|model| {
        matches!(model.purpose, None | Some(RoutePurpose::Inference))
            && !model.model_id.trim().is_empty()
    });
    if !url::Url::parse(host).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    }) || input.api_key.trim().is_empty()
        || input.api_key.starts_with('!')
        || input.api_key.contains(char::is_whitespace)
        || compaction.is_some_and(|id| !chats.clone().any(|model| model.model_id == id))
        || (options.is_some() && !web_search && !image_generation && chats.next().is_none())
    {
        return Err(error(
            "invalid_input",
            "A valid host, API key and eligible chat models or tools are required",
            None,
        ));
    }
    Ok(Config {
        version: Config::VERSION,
        extension_sha256: String::new(),
        asset_sha256: BTreeMap::new(),
        host: host.to_owned(),
        api_key: input.api_key.clone(),
        web_search,
        image_generation,
        compaction_model: compaction.map(str::to_owned),
        generated_sha256: None,
    })
}

/// 首个资源是入口文件，沿用 OMP v1 的摘要；其余受管文件各自记录摘要。
/// 本机已有用户配置只写入本机计划，不能作为下载或预览回传。
pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
    root: PathBuf,
    assets: &[(&str, &str)],
    native: Option<ConnectClientApplyPlan>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    // 若客户端目录在用户主目录下，桌面端还需检查 .pi、.omp 等中间目录不是链接。
    let boundary = match paths {
        ConfigPaths::Inspect(env) | ConfigPaths::Local(env) => {
            user_home(env).ok().filter(|home| root.starts_with(home))
        }
        ConfigPaths::Portable | ConfigPaths::Agent => None,
    };
    let boundary = boundary.as_deref().unwrap_or(&root);
    let config = paths.join(&root, "stravia.json");
    let refresh = input.omp.is_none();
    let mut selected = selected_config(input)?;
    let previous = if let Some(bytes) = existing.get(&config) {
        let mut previous = Config::verified(&config, bytes)?;
        if refresh {
            if previous.api_key != selected.api_key || previous.host != selected.host {
                return Err(conflict(&config));
            }
            selected.web_search = previous.web_search;
            selected.image_generation = previous.image_generation;
            if supports_compaction(input.tool) {
                selected.compaction_model = previous.compaction_model.take();
            }
        }
        Some(previous)
    } else if refresh && !matches!(paths, ConfigPaths::Inspect(_)) {
        return Err(error(
            "invalid_input",
            "Install a Stravia configuration before upgrading the extension",
            Some(&config),
        ));
    } else {
        None
    };
    for (index, &(name, source)) in assets.iter().enumerate() {
        let path = paths.join(&root, name);
        if let Some(bytes) = existing.get(&path)
            && bytes != source.as_bytes()
        {
            let expected = previous.as_ref().and_then(|config| {
                if index == 0 {
                    Some(&config.extension_sha256)
                } else {
                    config.asset_sha256.get(name)
                }
            });
            if !expected.is_some_and(|digest| *digest == sha256(bytes)) {
                return Err(conflict(&path));
            }
        }
        let digest = sha256(source.as_bytes());
        if index == 0 {
            selected.extension_sha256 = digest;
        } else {
            selected.asset_sha256.insert(name.to_owned(), digest);
        }
    }
    if matches!(paths, ConfigPaths::Agent) {
        // 校验摘要覆盖真实密钥；只在最后一次序列化前替换字段，不触碰其他同值文本。
        selected.update_digest();
        super::AGENT_KEY_PLACEHOLDER.clone_into(&mut selected.api_key);
        let mut files = vec![PlannedConnectClientFile {
            path: config.display().to_string(),
            root: root.display().to_string(),
            bytes: serde_json::to_vec_pretty(&selected).expect("serializable extension config"),
        }];
        if let Some(native) = native {
            files.extend(native.files);
        }
        return Ok(ConnectClientApplyPlan {
            files,
            downloads: assets
                .iter()
                .map(|&(name, source)| ConnectClientDownload {
                    path: paths.join(&root, name).display().to_string(),
                    content: source.to_owned(),
                })
                .collect(),
            paths: Vec::new(),
            preview: String::new(),
        });
    }
    let mut masked = serde_json::to_value(&selected).expect("serializable extension config");
    masked["apiKey"] = json!("********");
    let mut plan = ConnectClientApplyPlan {
        paths: Vec::new(),
        files: Vec::new(),
        downloads: Vec::new(),
        preview: format!("# {}\n{masked:#}", config.display()),
    };
    let generated = selected.generated();
    for &(name, source) in assets.iter().chain(&[("stravia.json", generated.as_str())]) {
        let path = paths.join(&root, name).display().to_string();
        if name != "stravia.json" {
            write!(plan.preview, "\n\n# {path}\n{source}").expect("write to string");
        }
        if !matches!(paths, ConfigPaths::Portable) {
            plan.files.push(PlannedConnectClientFile {
                path: path.clone(),
                root: boundary.display().to_string(),
                bytes: source.as_bytes().to_vec(),
            });
        }
        if matches!(paths, ConfigPaths::Portable) || matches!(input.tool, ConnectClientId::Omp) {
            plan.downloads.push(ConnectClientDownload {
                path: if matches!(input.tool, ConnectClientId::Omp) {
                    format!("~/.omp/agent/{name}")
                } else {
                    path.clone()
                },
                content: source.to_owned(),
            });
        }
        plan.paths.push(path);
    }
    if let Some(native) = native {
        write!(plan.preview, "\n\n{}", native.preview).expect("write to string");
        plan.paths.extend(native.paths);
        if matches!(paths, ConfigPaths::Portable) {
            for file in native.files {
                plan.downloads.push(ConnectClientDownload {
                    path: file.path,
                    content: String::from_utf8(file.bytes).expect("UTF-8 native patch"),
                });
            }
        } else {
            plan.files.extend(native.files.into_iter().map(|mut file| {
                file.root = boundary.display().to_string();
                file
            }));
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect_client_apply::tests::{environment, planned_text, standard_input};
    use crate::connect_client_apply::{
        OmpOptions, plan_connect_client_apply, preview_connect_client_apply,
    };

    #[test]
    fn global_compaction_is_neither_accepted_nor_restored_from_old_installations() {
        let home = tempfile::tempdir().unwrap();
        let env = environment(home.path());
        for tool in [
            ConnectClientId::Opencode,
            ConnectClientId::HermesAgent,
            ConnectClientId::Openclaw,
        ] {
            let mut input = standard_input(tool);
            input.omp = Some(OmpOptions {
                web_search: true,
                image_generation: false,
                compaction_model: Some("route-one".into()),
            });
            assert_eq!(
                preview_connect_client_apply(&input).unwrap_err().code,
                "invalid_input"
            );
            input.omp.as_mut().unwrap().compaction_model = None;
            let install = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
            let mut files: BTreeMap<_, _> = install
                .files
                .into_iter()
                .map(|file| (PathBuf::from(file.path), file.bytes))
                .collect();
            let (_, bytes) = files
                .iter_mut()
                .find(|(path, _)| path.ends_with("stravia.json"))
                .unwrap();
            // 构造带原版摘要的旧安装，而不是绕过手改检查。
            let mut config: Config = serde_json::from_slice(bytes).unwrap();
            config.compaction_model = Some("route-one".into());
            *bytes = config.generated().into_bytes();
            let yaml = home.path().join(".hermes").join("config.yaml");
            if matches!(tool, ConnectClientId::HermesAgent) {
                files.insert(yaml.clone(), b"auxiliary:\n  vision: {model: other}\n  compression: {provider: stravia, model: route-one}\n".to_vec());
            }
            for refresh in [false, true] {
                if refresh {
                    input.omp = None;
                    input.models.clear();
                }
                let plan = plan_connect_client_apply(&input, &env, &files).unwrap();
                let settings: serde_json::Value =
                    serde_json::from_str(&planned_text(&plan, "stravia.json")).unwrap();
                assert!(settings.get("compactionModel").is_none());
                assert_eq!(settings["webSearch"], true);
                if matches!(tool, ConnectClientId::HermesAgent) {
                    let document: serde_json::Value =
                        serde_saphyr::from_str(&planned_text(&plan, "config.yaml")).unwrap();
                    assert_eq!(document["auxiliary"], json!({"vision": {"model": "other"}}));
                    assert_eq!(document.get("plugins").is_none(), refresh);
                    assert!(plan.preview.contains("- auxiliary.compression"));
                }
            }
            if matches!(tool, ConnectClientId::HermesAgent) {
                files.insert(yaml.clone(), b"auxiliary:\n  compression: {provider: stravia, model: route-one, timeout: 30}\n".to_vec());
                let plan = plan_connect_client_apply(&input, &env, &files).unwrap();
                assert!(!plan.files.iter().any(|file| Path::new(&file.path) == yaml));
            }
        }
    }
}
