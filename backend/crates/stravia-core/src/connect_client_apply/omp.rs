use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::support::{ConfigPaths, error, parse_yaml, serialize_yaml, user_home};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan,
    ConnectClientDownload, PlannedConnectClientFile, omp_catalog,
};
use crate::db::models::RoutePurpose;

const EXTENSION: &str = concat!(include_str!("omp-tools.js"), "\n", include_str!("omp.js"));
static EXTENSION_SHA256: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| sha256(EXTENSION.as_bytes()));
const EXTENSION_PATH: &str = "~/.omp/agent/extensions/stravia.js";
const CONFIG_PATH: &str = "~/.omp/agent/stravia.json";

pub(super) fn targets(paths: &ConfigPaths<'_>) -> Result<[PathBuf; 4], ConnectClientApplyError> {
    paths.resolve(
        ["~", EXTENSION_PATH, CONFIG_PATH, "~/.omp/agent/models.yml"],
        |environment| {
            let home = user_home(environment)?;
            let agent = home.join(".omp").join("agent");
            Ok([
                home,
                agent.join("extensions").join("stravia.js"),
                agent.join("stravia.json"),
                agent.join("models.yml"),
            ])
        },
    )
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    version: u8,
    extension_sha256: String,
    host: String,
    api_key: String,
    web_search: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_model: Option<String>,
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
    // Detect manual edits independently of the newly selected key and routes.
    fn generated(mut self) -> String {
        self.generated_sha256 = None;
        let bytes = serde_json::to_vec(&self).expect("serializable omp config");
        self.generated_sha256 = Some(sha256(&bytes));
        serde_json::to_string_pretty(&self).expect("serializable omp config")
    }
}

fn conflict(path: &Path) -> ConnectClientApplyError {
    error(
        "merge_error",
        "Unrecognized or modified omp configuration or extension",
        Some(path),
    )
}

fn selected_config(input: &ConnectClientApplyInput) -> Result<Config, ConnectClientApplyError> {
    let host = input.host.trim_end_matches('/');
    let options = input.omp.as_ref();
    let web_search = options.is_some_and(|options| options.web_search);
    let image = options.and_then(|options| options.image_model.as_deref());
    let compaction = options.and_then(|options| options.compaction_model.as_deref());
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
        || image.is_some_and(|id| id.trim().is_empty())
        || compaction.is_some_and(|id| !chats.clone().any(|model| model.model_id == id))
        || (options.is_some() && !web_search && image.is_none() && chats.next().is_none())
    {
        return Err(error(
            "invalid_input",
            "A valid host, API key and eligible omp models or tools are required",
            None,
        ));
    }
    Ok(Config {
        version: 1,
        extension_sha256: EXTENSION_SHA256.clone(),
        host: host.to_owned(),
        api_key: input.api_key.clone(),
        web_search,
        image_model: image.map(str::to_owned),
        compaction_model: compaction.map(str::to_owned),
        generated_sha256: None,
    })
}

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [root, extension, config, legacy] = targets(paths)?;
    let mut selected = selected_config(input)?;
    let refresh = input.omp.is_none();
    if refresh && !existing.contains_key(&config) {
        return Err(error(
            "invalid_input",
            "Install an omp configuration before upgrading the extension",
            Some(&config),
        ));
    }
    let mut installed_digest = None;
    if let Some(bytes) = existing.get(&config) {
        let previous: Config = serde_json::from_slice(bytes).map_err(|_| conflict(&config))?;
        if previous.version != selected.version || previous.api_key.starts_with('!') {
            return Err(conflict(&config));
        }
        installed_digest = Some(previous.extension_sha256.clone());
        // No explicit selections means an extension-only refresh, never a preference reset.
        if refresh {
            if previous.api_key != selected.api_key || previous.host != selected.host {
                return Err(conflict(&config));
            }
            selected.web_search = previous.web_search;
            selected.image_model.clone_from(&previous.image_model);
            selected
                .compaction_model
                .clone_from(&previous.compaction_model);
        }
        if previous.generated().as_bytes() != bytes {
            return Err(conflict(&config));
        }
    }
    if let Some(bytes) = existing.get(&extension)
        && bytes != EXTENSION.as_bytes()
        && !installed_digest.is_some_and(|digest| digest == sha256(bytes))
    {
        return Err(conflict(&extension));
    }
    let migration = migrate(&legacy, existing.get(&legacy), input)?;
    let mut masked = serde_json::to_value(&selected).expect("serializable omp config");
    masked["apiKey"] = json!("********");
    let downloads = vec![
        ConnectClientDownload {
            path: EXTENSION_PATH.to_owned(),
            content: EXTENSION.to_owned(),
        },
        ConnectClientDownload {
            path: CONFIG_PATH.to_owned(),
            content: selected.generated(),
        },
    ];
    let mut plan = ConnectClientApplyPlan {
        paths: vec![
            extension.display().to_string(),
            config.display().to_string(),
        ],
        files: Vec::new(),
        downloads,
        preview: format!(
            "# {}\n{masked:#}\n\n# {}\n{EXTENSION}",
            config.display(),
            extension.display()
        ),
    };
    if matches!(paths, ConfigPaths::Local(_)) {
        for (path, download) in plan.paths.iter().zip(&plan.downloads) {
            plan.files.push(PlannedConnectClientFile {
                path: path.clone(),
                root: root.display().to_string(),
                bytes: download.content.as_bytes().to_vec(),
            });
        }
    }
    if let Some(bytes) = migration {
        write!(
            plan.preview,
            "\n\n# {}\n- providers.stravia",
            legacy.display()
        )
        .expect("write to string");
        let path = legacy.display().to_string();
        plan.paths.push(path.clone());
        plan.files.push(PlannedConnectClientFile {
            path,
            bytes,
            root: root.display().to_string(),
        });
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
    // YAML diagnostics can contain source lines, including other providers' secrets.
    let mut document = parse_yaml(path, Some(bytes))
        .map_err(|_| error("parse_error", "Cannot parse omp models", Some(path)))?;
    let Some(providers) = document.get_mut("providers") else {
        return Ok(None);
    };
    let providers = providers.as_object_mut().ok_or_else(|| conflict(path))?;
    let Some(mut provider) = providers.remove("stravia") else {
        return Ok(None);
    };
    // The old writer had no ownership marker. Match every field against the selected
    // instance, key and authorized catalog; never infer capabilities from editable YAML.
    let models = provider
        .as_object_mut()
        .and_then(|fields| fields.remove("models"))
        .ok_or_else(|| conflict(path))?;
    if provider
        != json!({
            "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
            "apiKey": input.api_key,
            "api": "openai-responses",
            "authHeader": true,
            "compat": { "supportsStrictMode": true, "statefulResponses": true },
        })
    {
        return Err(conflict(path));
    }
    let models = models
        .as_array()
        .filter(|models| !models.is_empty())
        .ok_or_else(|| conflict(path))?;
    let catalog = omp_catalog(&input.models, input.transparent_image_input_enabled);
    let mut authorized: HashMap<_, _> = catalog["models"]
        .as_array()
        .expect("omp models")
        .iter()
        .map(|model| (model["id"].as_str().expect("route ID"), model))
        .collect();
    for model in models {
        let id = model["id"].as_str().ok_or_else(|| conflict(path))?;
        if authorized.remove(id) != Some(model) {
            return Err(conflict(path));
        }
    }
    serialize_yaml(path, &document)
        .map(Some)
        .map_err(|_| conflict(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{
        ConnectClientId, OmpOptions, plan_connect_client_apply, preview_connect_client_apply,
    };

    #[test]
    fn portable_files_match_desktop_without_reading_server_home() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: true,
            image_model: Some("Image".to_owned()),
            compaction_model: Some("route-one".to_owned()),
        });
        let plan = preview_connect_client_apply(&input).unwrap();
        assert_eq!(
            plan.paths,
            [
                "~/.omp/agent/extensions/stravia.js",
                "~/.omp/agent/stravia.json"
            ]
        );
        assert!(plan.files.is_empty());
        assert!(!plan.preview.contains(&input.api_key));
        let desktop = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        assert_eq!(desktop.downloads, plan.downloads);
        assert_eq!(plan.downloads.len(), 2);
        for download in &plan.downloads {
            let suffix = download.path.rsplit('/').next().unwrap();
            assert_eq!(download.content, planned_text(&desktop, suffix));
        }
        assert!(!planned_text(&desktop, "stravia.js").contains(&input.api_key));
        let config: Value = serde_json::from_str(&planned_text(&desktop, "stravia.json")).unwrap();
        assert_eq!(config["apiKey"], input.api_key);
        assert_eq!(config["imageModel"], "Image");
        assert_eq!(config["webSearch"], true);
        assert_eq!(config["compactionModel"], "route-one");
        assert!(config.get("models").is_none());
        let error =
            plan_connect_client_apply(&input, &BTreeMap::new(), &BTreeMap::new()).unwrap_err();
        assert_eq!(error.code, "global_path_unavailable");
    }

    #[test]
    fn tools_can_stand_alone_but_compaction_requires_an_exact_chat_id() {
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: true,
            image_model: None,
            compaction_model: Some("Route-One".to_owned()),
        });
        assert_eq!(
            preview_connect_client_apply(&input).unwrap_err().code,
            "invalid_input"
        );
        input.models.clear();
        input.omp.as_mut().unwrap().compaction_model = None;
        let plan = preview_connect_client_apply(&input).unwrap();
        let config: Value = serde_json::from_str(&plan.downloads[1].content).unwrap();
        assert_eq!(config["webSearch"], true);
        assert!(config.get("imageModel").is_none());
        assert!(config.get("compactionModel").is_none());
        input.omp.as_mut().unwrap().web_search = false;
        assert_eq!(
            preview_connect_client_apply(&input).unwrap_err().code,
            "invalid_input"
        );
        input.omp.as_mut().unwrap().image_model = Some("paint".to_owned());
        let plan = preview_connect_client_apply(&input).unwrap();
        let config: Value = serde_json::from_str(&plan.downloads[1].content).unwrap();
        assert_eq!(config["imageModel"], "paint");
        assert_eq!(config["webSearch"], false);
    }

    #[test]
    fn reapply_checks_ownership_of_both_files_before_changing_selections() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: false,
            image_model: None,
            compaction_model: None,
        });
        let plan = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let existing = plan
            .files
            .into_iter()
            .map(|file| (PathBuf::from(file.path), file.bytes))
            .collect::<BTreeMap<_, _>>();
        input.api_key = "replacement".to_owned();
        let updated = plan_connect_client_apply(&input, &env, &existing).unwrap();
        let config: Value = serde_json::from_str(&planned_text(&updated, "stravia.json")).unwrap();
        assert_eq!(config["apiKey"], "replacement");
        for path in existing.keys() {
            let mut edited = existing.clone();
            let content = edited.get_mut(path).unwrap();
            if path.ends_with("stravia.js") {
                content.extend_from_slice(b"\ncustom();");
            } else {
                let mut config: Value = serde_json::from_slice(content).unwrap();
                config["webSearch"] = json!(true);
                *content = serde_json::to_vec_pretty(&config).unwrap();
            }
            let error = plan_connect_client_apply(&input, &env, &edited).unwrap_err();
            assert_eq!(error.path, Some(path.display().to_string()));
            assert!(!error.message.contains("sk-standard"));
        }
    }

    #[test]
    fn extension_only_refresh_keeps_explicit_preferences_but_not_across_keys() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: true,
            image_model: Some("paint".to_owned()),
            compaction_model: Some("route-one".to_owned()),
        });
        let original = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let existing = original
            .files
            .into_iter()
            .map(|file| (PathBuf::from(file.path), file.bytes))
            .collect();
        input.omp = None;
        input.models.clear();
        assert!(plan_connect_client_apply(&input, &env, &BTreeMap::new()).is_err());
        let refresh = plan_connect_client_apply(&input, &env, &existing).unwrap();
        assert_eq!(refresh.downloads, original.downloads);
        input.api_key = "replacement".to_owned();
        assert!(plan_connect_client_apply(&input, &env, &existing).is_err());
        input.models.push(model("new", "New"));
        input.omp = Some(OmpOptions {
            web_search: false,
            image_model: None,
            compaction_model: None,
        });
        let switched = plan_connect_client_apply(&input, &env, &existing).unwrap();
        let config: Value = serde_json::from_str(&planned_text(&switched, "stravia.json")).unwrap();
        assert_eq!(config["webSearch"], false);
        assert!(config.get("imageModel").is_none());
        assert!(config.get("compactionModel").is_none());
    }

    #[test]
    fn omp_does_not_install_command_credentials() {
        let mut input = standard_input(ConnectClientId::Omp);
        input.api_key = "!synthetic-key".to_owned();
        let error = preview_connect_client_apply(&input).unwrap_err();
        assert_eq!(error.code, "invalid_input");
        assert!(!error.message.contains(&input.api_key));
    }

    #[test]
    fn migration_refuses_manual_overrides_and_does_not_rewrite_unrelated_yaml() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: false,
            image_model: None,
            compaction_model: None,
        });
        let path = temporary.path().join(".omp/agent/models.yml");
        let plan = |bytes| {
            plan_connect_client_apply(&input, &env, &BTreeMap::from([(path.clone(), bytes)]))
        };
        let other =
            plan(b"providers:\n  other: {}\nmodelRoles:\n  default: other/current\n".to_vec())
                .unwrap();
        assert!(
            other
                .files
                .iter()
                .all(|file| !file.path.ends_with("models.yml"))
        );
        for invalid in [
            "providers: [sk-standard",
            "providers: {stravia: {apiKey: sk-standard}}",
            r#"providers:
  stravia:
    api: openai-responses
    authHeader: true
    apiKey: sk-standard
    baseUrl: http://127.0.0.1:7331/v1
    compat: {supportsStrictMode: true, statefulResponses: true}
    models:
      - id: route-one
        name: Route One
        reasoning: false
        input: [text]
        preferWebsockets: true
        remoteCompaction: {enabled: true, compactEndpoint: /v1/responses/compact}
"#,
        ] {
            let error = plan(invalid.as_bytes().to_vec()).unwrap_err();
            assert_eq!(error.path, Some(path.display().to_string()));
            assert!(!error.message.contains(&input.api_key));
        }
    }

    #[test]
    fn migration_requires_exact_generated_values_and_keeps_model_roles() {
        let temporary = tempfile::tempdir().unwrap();
        let env = environment(temporary.path());
        let mut input = standard_input(ConnectClientId::Omp);
        input.omp = Some(OmpOptions {
            web_search: false,
            image_model: None,
            compaction_model: None,
        });
        let path = temporary.path().join(".omp/agent/models.yml");
        let mut image = model("Image", "Image");
        image.purpose = Some(RoutePurpose::ImageGeneration);
        image.supported_thinking_levels.clear();
        input.models.push(image);
        let provider = json!({
            "baseUrl": "http://127.0.0.1:7331/v1",
            "apiKey": "sk-standard",
            "api": "openai-responses",
            "authHeader": true,
            "compat": { "supportsStrictMode": true, "statefulResponses": true },
            "models": [{
                "id": "route-one", "name": "Route One", "contextWindow": 200000,
                "input": ["text", "image"], "imageCountBudget": 20,
                "preferWebsockets": true, "reasoning": true,
                "thinking": {"mode": "effort", "efforts": ["medium"]}
            }, {
                "id": "Image", "name": "Image", "contextWindow": 200000,
                "input": ["text", "image"], "imageCountBudget": 20,
                "preferWebsockets": true, "reasoning": false
            }]
        });
        let unrelated = json!({
            "providers": {"other": {"apiKey": "other-secret", "enabled": true}},
            "modelRoles": {"default": "other/current", "smol": "stravia/route-one"},
            "settings": {"count": 10}
        });
        let plan = |provider| {
            let mut document = unrelated.clone();
            document["providers"]["stravia"] = provider;
            let existing = BTreeMap::from([(path.clone(), serde_json::to_vec(&document).unwrap())]);
            plan_connect_client_apply(&input, &env, &existing)
        };
        let migrated = plan(provider.clone()).unwrap();
        assert_eq!(migrated.downloads.len(), 2);
        assert!(!migrated.preview.contains("other-secret"));
        let document: Value =
            serde_saphyr::from_str(&planned_text(&migrated, "models.yml")).unwrap();
        assert_eq!(document, unrelated);
        for (field, changed) in [
            ("/models/0/name", json!("Custom")),
            ("/models/0/contextWindow", json!(100000)),
            ("/models/0/thinking/efforts", json!(["low"])),
            ("/models/0/id", json!("stale")),
            ("/compat/statefulResponses", json!(false)),
            ("/apiKey", json!("different-key")),
        ] {
            let mut edited = provider.clone();
            *edited.pointer_mut(field).unwrap() = changed;
            let error = plan(edited).unwrap_err();
            assert_eq!(error.path, Some(path.display().to_string()));
            assert!(!error.message.contains(&input.api_key));
        }
    }

    #[test]
    fn omp_uses_each_routes_default_thinking_level() {
        let defaults = [
            Some("high"),
            Some("xhigh"),
            Some("off"),
            Some("medium"),
            Some("low"),
            Some("minimal"),
            Some("max"),
            None,
        ];
        let routes = defaults.iter().enumerate().map(|(index, default)| {
            serde_json::from_value(json!({
                "modelId": format!("route-{index}"),
                "displayName": format!("Route {index}"),
                "supportedThinkingLevels": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "defaultThinkingLevel": default,
            })).unwrap()
        }).collect::<Vec<_>>();
        let catalog = omp_catalog(&routes, false);
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), defaults.len());
        for (model, expected) in models.iter().zip(defaults) {
            assert_eq!(
                model["thinking"].get("defaultLevel"),
                expected
                    .filter(|level| *level != "off")
                    .map(Value::from)
                    .as_ref()
            );
        }
    }

    #[test]
    fn omp_projects_model_limits_and_v2_compaction_without_changing_pi() {
        let mut input = standard_input(ConnectClientId::Pi);
        input.models[0].supports_remote_compaction = true;
        input.models[1].supports_image_input = false;
        input.models.push(model("unknown", "Unknown"));
        let catalog = omp_catalog(&input.models, false);
        assert!(catalog.get("remoteCompaction").is_none());
        let models = &catalog["models"];
        assert_eq!(models[0]["id"], "route-one");
        assert_eq!(models[0]["contextWindow"], 200_000);
        assert!(models[0].get("maxTokens").is_none());
        assert_eq!(models[0]["preferWebsockets"], true);
        assert_eq!(models[0]["imageCountBudget"], 20);
        assert_eq!(
            models[0]["remoteCompaction"],
            json!({"enabled": true, "v2StreamingEnabled": true})
        );
        assert_eq!(models[1]["id"], "route-two");
        assert_eq!(models[1]["preferWebsockets"], true);
        assert!(models[1].get("imageCountBudget").is_none());
        assert!(models[1].get("remoteCompaction").is_none());
        assert!(models[2].get("remoteCompaction").is_none());
        assert_eq!(
            omp_catalog(&input.models, true)["models"][1]["imageCountBudget"],
            20
        );
        let temporary = tempfile::tempdir().unwrap();
        let pi =
            plan_connect_client_apply(&input, &environment(temporary.path()), &BTreeMap::new())
                .unwrap();
        let document: Value = serde_json::from_str(&planned_text(&pi, "models.json")).unwrap();
        let provider = &document["providers"]["stravia"];
        assert!(provider.get("compat").is_none());
        assert!(provider.get("remoteCompaction").is_none());
        for model in provider["models"].as_array().unwrap() {
            assert!(model.get("imageCountBudget").is_none());
            assert!(model.get("preferWebsockets").is_none());
            assert!(model.get("remoteCompaction").is_none());
        }
        for enabled in [true, false] {
            for model in &mut input.models {
                model.supports_remote_compaction = enabled;
            }
            let catalog = omp_catalog(&input.models, false);
            assert!(catalog.get("remoteCompaction").is_none());
            for model in catalog["models"].as_array().unwrap() {
                assert_eq!(
                    model.get("remoteCompaction"),
                    enabled
                        .then(|| json!({"enabled": true, "v2StreamingEnabled": true}))
                        .as_ref()
                );
            }
        }
    }
}
