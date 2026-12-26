use std::collections::BTreeMap;

use super::{
    AGENT_KEY_PLACEHOLDER, ConnectClientApplyInput, ConnectClientApplyPlan, ConnectClientId,
    ConnectClientModel, agent_connect_client_files, antigravity_catalog, codex_catalog,
    plan_connect_client_apply, preview_connect_client_apply,
};

pub(super) fn model(id: &str, display_name: &str) -> ConnectClientModel {
    ConnectClientModel {
        model_id: id.to_owned(),
        display_name: display_name.to_owned(),
        purpose: Some(crate::db::models::RoutePurpose::Inference),
        supported_thinking_levels: vec!["off".to_owned(), "medium".to_owned()],
        default_thinking_level: None,
        supports_image_input: true,
        supports_remote_compaction: false,
        context_window: Some(200_000),
        max_output_tokens: None,
    }
}

pub(super) fn environment(home: &std::path::Path) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    environment.insert(
        if cfg!(windows) { "USERPROFILE" } else { "HOME" }.to_owned(),
        home.display().to_string(),
    );
    environment
}

pub(super) fn standard_input(tool: ConnectClientId) -> ConnectClientApplyInput {
    ConnectClientApplyInput {
        tool,
        host: "http://127.0.0.1:7331".to_owned(),
        api_key: "sk-standard".to_owned(),
        models: vec![
            model("route-one", "Route One"),
            model("route-two", "Friendly Two"),
        ],
        transparent_image_input_enabled: false,
        omp: None,
        mappings: None,
    }
}

pub(super) fn planned_text(plan: &ConnectClientApplyPlan, suffix: &str) -> String {
    let file = plan
        .files
        .iter()
        .find(|file| file.path.ends_with(suffix))
        .unwrap_or_else(|| panic!("missing planned file ending with {suffix}"));
    String::from_utf8(file.bytes.clone()).expect("UTF-8 config")
}

#[test]
fn projects_output_limits_only_to_supported_clients() {
    for (context, output, expected_output, expected_budget) in [
        (Some(200_000), Some(96_000), Some(96_000), 96_000),
        (Some(272_000), Some(393_216), Some(272_000), 272_000),
        (Some(8_192), Some(128_000), Some(8_192), 8_192),
        (Some(200_000), None, None, 64_000),
        (Some(8_192), None, None, 8_192),
        (None, None, None, 64_000),
        (None, Some(96_000), Some(96_000), 96_000),
    ] {
        let mut input = standard_input(ConnectClientId::Pi);
        input.models[0].context_window = context;
        input.models[0].max_output_tokens = output;
        let catalog = super::omp_catalog(&input.models, false);
        assert_eq!(catalog["models"][0]["maxTokens"], expected_budget);
        assert_eq!(
            catalog["models"][0].get("maxOutputTokens"),
            expected_output.map(serde_json::Value::from).as_ref()
        );
        for (tool, path) in [
            (ConnectClientId::Pi, "/providers/stravia/models/0/maxTokens"),
            (
                ConnectClientId::Openclaw,
                "/models/providers/stravia/models/0/maxTokens",
            ),
            (
                ConnectClientId::Opencode,
                "/provider/stravia/models/route-one/limit/output",
            ),
            (
                ConnectClientId::Zcode,
                "/config/modelConfigRules/providerModelRules/0/config/optionSpecs/maxOutputTokens/max",
            ),
        ] {
            input.tool = tool;
            let plan = preview_connect_client_apply(&input).unwrap();
            let doc: serde_json::Value =
                serde_json::from_str(plan.preview.split_once('\n').unwrap().1).unwrap();
            if matches!(tool, ConnectClientId::Opencode) && context.is_none() {
                assert!(
                    doc["provider"]["stravia"]["models"]["route-one"]
                        .get("limit")
                        .is_none()
                );
                continue;
            }
            let value = if matches!(tool, ConnectClientId::Zcode) {
                expected_output
            } else {
                Some(expected_budget)
            };
            assert_eq!(
                doc.pointer(path),
                value.map(serde_json::Value::from).as_ref(),
                "{tool:?}"
            );
            if matches!(tool, ConnectClientId::Opencode) {
                assert_eq!(
                    doc["provider"]["stravia"]["models"]["route-one"]["limit"]["context"],
                    context.unwrap()
                );
            }
        }
        // DeepSeek Harness 静态配置中的 maxTokens 亦不超过 contextWindow
        input.tool = ConnectClientId::DeepseekHarness;
        let dsh_plan = preview_connect_client_apply(&input).unwrap();
        let (patch_yaml, _) = dsh_plan
            .preview
            .split_once("\n# $DSH_HOME/.credentials.yaml\n")
            .expect("DeepSeek Harness preview sections");
        let patch_yaml = patch_yaml
            .strip_prefix("# $DSH_HOME/cordis.patch.yml\n")
            .expect("DeepSeek Harness patch header");
        let dsh_yaml: serde_json::Value =
            serde_saphyr::from_str(patch_yaml).expect("DeepSeek Harness patch YAML");
        assert_eq!(
            dsh_yaml[0]["insert"][0]["config"]["models"][0].get("maxTokens"),
            expected_output.map(serde_json::Value::from).as_ref(),
            "DeepSeekHarness"
        );
    }
}

#[test]
fn unsupported_clients_do_not_project_output_limits() {
    for mut input in [
        claude_input(),
        standard_input(ConnectClientId::Workbuddy),
        standard_input(ConnectClientId::Trae),
        standard_input(ConnectClientId::HermesAgent),
    ] {
        let before = preview_connect_client_apply(&input).unwrap().preview;
        for entry in &mut input.models {
            entry.max_output_tokens = Some(96_000);
        }
        assert_eq!(
            preview_connect_client_apply(&input).unwrap().preview,
            before
        );
    }
    let mut input = standard_input(ConnectClientId::CodexCli);
    let before = codex_catalog(&input.models, false);
    input.models[0].max_output_tokens = Some(96_000);
    assert_eq!(codex_catalog(&input.models, false), before);
}

#[test]
fn agent_codex_substitutes_only_the_bearer_token() {
    let mut input = standard_input(ConnectClientId::CodexCli);
    input.api_key = "stravia".into();
    let (configs, assets) = agent_connect_client_files(&input).unwrap();
    assert!(assets.is_empty());
    assert_eq!(configs[0].path, "~/.codex/config.toml");
    let document: toml::Table = toml::from_str(&configs[0].content).unwrap();
    assert_eq!(document["model_provider"].as_str(), Some("stravia"));
    assert_eq!(
        document["model_providers"]["stravia"]["experimental_bearer_token"].as_str(),
        Some(AGENT_KEY_PLACEHOLDER)
    );
    let original =
        super::plan_client_config(&input, super::ConfigPaths::Portable, &BTreeMap::new()).unwrap();
    assert_eq!(
        configs[0]
            .content
            .replace(AGENT_KEY_PLACEHOLDER, &input.api_key),
        planned_text(&original, "config.toml")
    );
    input.host.push_str(AGENT_KEY_PLACEHOLDER);
    assert_eq!(
        agent_connect_client_files(&input).unwrap_err().code,
        "invalid_input"
    );
}

#[test]
fn agent_templates_preserve_repeated_model_keys_and_yaml_strings() {
    let mut input = standard_input(ConnectClientId::Workbuddy);
    let (configs, _) = agent_connect_client_files(&input).unwrap();
    let models: Vec<serde_json::Value> = serde_json::from_str(&configs[0].content).unwrap();
    assert_eq!(models.len(), input.models.len());
    assert!(
        models
            .iter()
            .all(|model| model["apiKey"] == AGENT_KEY_PLACEHOLDER)
    );

    input.tool = ConnectClientId::Trae;
    input.api_key = "123".into();
    let (configs, _) = agent_connect_client_files(&input).unwrap();
    let restored = configs[0]
        .content
        .replace(AGENT_KEY_PLACEHOLDER, &input.api_key);
    let yaml: serde_json::Value = serde_saphyr::from_str(&restored).unwrap();
    assert_eq!(yaml["model_providers"]["stravia"]["api_key"], "123");
}

#[test]
fn agent_openclaw_separates_manifests_and_restores_upgradeable_config() {
    let mut input = standard_input(ConnectClientId::Openclaw);
    assert!(agent_connect_client_files(&input).is_err());
    input.models.clear();
    assert!(agent_connect_client_files(&input).is_err());
    input.omp = Some(super::OmpOptions {
        web_search: true,
        image_generation: false,
        compaction_model: None,
    });
    let (configs, assets) = agent_connect_client_files(&input).unwrap();
    assert_eq!(configs.len(), 2);
    assert!(
        configs
            .iter()
            .any(|file| file.path == "~/.openclaw/openclaw.json")
    );
    for name in ["index.js", "package.json", "openclaw.plugin.json"] {
        let path = format!("~/.openclaw/extensions/stravia/{name}");
        assert!(assets.iter().any(|file| file.path == path));
    }
    let home = tempfile::tempdir().unwrap();
    let env = environment(home.path());
    let install = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
    let mut snapshot = BTreeMap::new();
    for file in configs.into_iter().chain(assets) {
        assert!(!file.content.contains(&input.api_key));
        let path =
            super::support::join_relative(home.path(), file.path.strip_prefix("~/").unwrap());
        let restored = file.content.replace(AGENT_KEY_PLACEHOLDER, &input.api_key);
        if path.ends_with("stravia.json") {
            assert_eq!(restored, planned_text(&install, "stravia.json"));
        }
        snapshot.insert(path, restored.into_bytes());
    }
    input.omp = None;
    let upgrade = plan_connect_client_apply(&input, &env, &snapshot).unwrap();
    assert_eq!(
        planned_text(&upgrade, "stravia.json"),
        planned_text(&install, "stravia.json")
    );
}

#[test]
fn pi_and_omp_downloads_match_the_three_file_nix_bundle() {
    // 外部 stravia-gateway.nix 以单个换行拼接三个文件；升级时两种安装方式应生成相同字节。
    for (tool, adapter) in [
        (ConnectClientId::Pi, include_str!("pi.js")),
        (ConnectClientId::Omp, include_str!("omp.js")),
    ] {
        let mut input = standard_input(tool);
        input.omp = Some(super::OmpOptions {
            web_search: true,
            image_generation: false,
            compaction_model: None,
        });
        let plan = preview_connect_client_apply(&input).unwrap();
        let extension = plan
            .downloads
            .iter()
            .find(|file| file.path.ends_with("extensions/stravia.js"))
            .unwrap();
        let expected = [
            include_str!("omp-tools.js"),
            include_str!("catalog.js"),
            adapter,
        ]
        .join("\n");
        assert!(extension.content == expected, "unexpected {tool:?} bundle");
    }
}

#[test]
fn extension_installations_preserve_settings_and_reject_edited_files() {
    use super::{OmpOptions, connect_client_targets};
    use std::path::PathBuf;

    let home = tempfile::tempdir().unwrap();
    let env = environment(home.path());
    for tool in [
        ConnectClientId::DeepseekHarness,
        ConnectClientId::Pi,
        ConnectClientId::Opencode,
        ConnectClientId::Openclaw,
        ConnectClientId::HermesAgent,
    ] {
        let mut input = standard_input(tool);
        input.models.clear();
        input.omp = Some(OmpOptions {
            web_search: true,
            image_generation: false,
            compaction_model: None,
        });
        let portable = preview_connect_client_apply(&input).unwrap();
        assert!(!portable.preview.contains(&input.api_key));
        let installed = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let snapshot: BTreeMap<_, _> = installed
            .files
            .into_iter()
            .map(|file| (PathBuf::from(file.path), file.bytes))
            .collect();
        for file in &portable.downloads {
            let path =
                super::support::join_relative(home.path(), file.path.strip_prefix("~/").unwrap());
            if path.ends_with("stravia.json") {
                assert_eq!(snapshot[&path], file.content.as_bytes());
            } else {
                assert!(!file.content.contains(&input.api_key));
            }
        }
        input.omp = None;
        let targets = connect_client_targets(&input, &env).unwrap();
        assert!(
            snapshot
                .keys()
                .all(|path| targets.iter().any(|(_, target)| path == target))
        );
        let refreshed = plan_connect_client_apply(&input, &env, &snapshot).unwrap();
        let config: serde_json::Value =
            serde_json::from_str(&planned_text(&refreshed, "stravia.json")).unwrap();
        assert_eq!(config["webSearch"], true);
        assert_eq!(config["imageGeneration"], false);
        for file in &refreshed.files {
            let path = PathBuf::from(&file.path);
            let mut edited = snapshot.clone();
            edited.get_mut(&path).unwrap().extend_from_slice(b" ");
            let error = plan_connect_client_apply(&input, &env, &edited).unwrap_err();
            assert_eq!(error.path.as_deref(), Some(file.path.as_str()));
        }
        input.api_key = "different-test-key".to_owned();
        assert_eq!(
            plan_connect_client_apply(&input, &env, &snapshot)
                .unwrap_err()
                .code,
            "merge_error"
        );
    }
}

#[test]
fn pi_and_hermes_migrate_only_recognizable_static_model_entries() {
    use super::OmpOptions;
    use std::path::PathBuf;
    let home = tempfile::tempdir().unwrap();
    let env = environment(home.path());
    for (tool, name) in [
        (ConnectClientId::Pi, "models.json"),
        (ConnectClientId::HermesAgent, "config.yaml"),
    ] {
        let mut input = standard_input(tool);
        let legacy = plan_connect_client_apply(&input, &env, &BTreeMap::new()).unwrap();
        let path = PathBuf::from(
            legacy
                .files
                .iter()
                .find(|file| file.path.ends_with(name))
                .unwrap()
                .path
                .clone(),
        );
        let mut current: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&legacy, name)).unwrap();
        current["providers"]["unrelated"] = serde_json::json!({"key":"private-other"});
        input.models.push(model("new-model", "New model"));
        input.omp = Some(OmpOptions {
            web_search: false,
            image_generation: false,
            compaction_model: None,
        });
        let migrate = |doc: &serde_json::Value| {
            plan_connect_client_apply(
                &input,
                &env,
                &BTreeMap::from([(path.clone(), serde_json::to_vec(doc).unwrap())]),
            )
        };
        let plan = migrate(&current).unwrap();
        assert!(!plan.preview.contains("private-other"));
        let migrated: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&plan, name)).unwrap();
        assert!(migrated["providers"].get("stravia").is_none());
        assert_eq!(
            migrated["providers"]["unrelated"],
            current["providers"]["unrelated"]
        );
        current["providers"]["stravia"]["custom"] = serde_json::json!(true);
        assert_eq!(migrate(&current).unwrap_err().code, "merge_error");
    }
}

#[test]
fn hermes_install_keeps_custom_auxiliary_tasks_and_respects_disabled_plugins() {
    use super::OmpOptions;
    let home = tempfile::tempdir().unwrap();
    let env = environment(home.path());
    let path = home.path().join(".hermes").join("config.yaml");
    let mut input = standard_input(ConnectClientId::HermesAgent);
    input.omp = Some(OmpOptions {
        web_search: true,
        image_generation: false,
        compaction_model: None,
    });
    let auxiliary = serde_json::json!({"vision": {"model":"other"}, "compression": {"provider":"stravia", "model":"route-one"}});
    let mut files = BTreeMap::from([(
        path.clone(),
        serde_json::to_vec(&serde_json::json!({"auxiliary": auxiliary})).unwrap(),
    )]);
    let plan = plan_connect_client_apply(&input, &env, &files).unwrap();
    let doc: serde_json::Value =
        serde_saphyr::from_str(&planned_text(&plan, "config.yaml")).unwrap();
    assert_eq!(doc["auxiliary"], auxiliary);
    assert_eq!(doc["plugins"]["enabled"], serde_json::json!(["stravia"]));
    files.insert(path, b"plugins:\n  disabled: [stravia]".to_vec());
    assert_eq!(
        plan_connect_client_apply(&input, &env, &files)
            .unwrap_err()
            .code,
        "merge_error"
    );
}

#[test]
fn search_and_text_retrieval_routes_are_excluded_from_client_bindings() {
    use crate::db::models::RoutePurpose;
    let mut input = standard_input(ConnectClientId::Opencode);
    let original_count = input.models.len();
    for purpose in [
        RoutePurpose::WebSearch,
        RoutePurpose::Embedding,
        RoutePurpose::Rerank,
    ] {
        input.models.push(ConnectClientModel {
            purpose: Some(purpose),
            ..model(&format!("hidden-{}", purpose.as_str()), "Not a chat model")
        });
    }
    let plan = preview_connect_client_apply(&input).expect("client preview");
    assert!(!plan.preview.contains("hidden-"));
    for catalog in [
        codex_catalog(&input.models, false),
        antigravity_catalog(&input.models, false),
        super::omp_catalog(&input.models, false),
    ] {
        assert!(!catalog.to_string().contains("hidden-"));
    }
    input.models.drain(..original_count);
    assert_eq!(
        preview_connect_client_apply(&input).unwrap_err().code,
        "invalid_input"
    );
}

#[test]
fn every_non_claude_client_upserts_owned_configuration_without_selecting_a_model() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut environment = environment(temporary.path());
    environment.insert(
        "XDG_CONFIG_HOME".to_owned(),
        temporary.path().join("xdg").display().to_string(),
    );
    environment.insert(
        "OPENCLAW_STATE_DIR".to_owned(),
        temporary.path().join("openclaw").display().to_string(),
    );
    environment.insert(
        "HERMES_HOME".to_owned(),
        temporary.path().join("hermes").display().to_string(),
    );
    environment.insert(
        "DSH_HOME".to_owned(),
        temporary.path().join("dsh").display().to_string(),
    );
    environment.insert(
        "PI_CODING_AGENT_DIR".to_owned(),
        temporary.path().join("pi").display().to_string(),
    );

    let cases = [
        (
            ConnectClientId::Opencode,
            "opencode.json",
            br#"{"model":"other/current","provider":{"other":{"name":"Other"}}}"#.as_slice(),
        ),
        (
            ConnectClientId::Openclaw,
            "openclaw.json",
            br#"{ // valid JSON5
                agents: { defaults: { model: { primary: 'other/current', }, }, },
                models: { providers: { other: { name: 'Other' }, }, },
            }"#
            .as_slice(),
        ),
        (
            ConnectClientId::HermesAgent,
            "config.yaml",
            b"providers:\n  other:\n    api: https://other.invalid\nmodel:\n  provider: other\n  default: current\nhooks:\n  enabled: true\n"
                .as_slice(),
        ),
        (
            ConnectClientId::Trae,
            "trae_config.yaml",
            b"agents:\n  trae_agent:\n    model: existing\nmodel_providers:\n  other:\n    provider: openai\n"
                .as_slice(),
        ),
        (
            ConnectClientId::Workbuddy,
            "models.json",
            br#"[{"id":"other","vendor":"Custom","url":"https://other.invalid"},{"id":"stale","vendor":"Stravia"}]"#
                .as_slice(),
        ),
        (
            ConnectClientId::Zcode,
            "provider_config.json",
            br#"{"schemaVersion":1,"config":{"providerConfigRules":{"providerRules":[{"providerId":"custom:other","providerName":"Other","enabled":true,"config":{"group":"standard-personal","access":{"type":"api-key","apiKey":"other-key"},"api":{"type":"openai-chat-completions","baseUrl":"https://other.invalid/v1"},"personalModelIds":["current"]}}]},"modelConfigRules":{"providerModelRules":[],"manualProviderModelRules":[]},"defaultModelSelection":{"providerId":"custom:other","modelId":"current"}}}"#.as_slice(),
        ),
        (
            ConnectClientId::DeepseekHarness,
            "cordis.patch.yml",
            b"- id: agent-default-model\n  config:\n    model: other/current\n- id: llm-pi-ai\n  name: '@deepseek-ai/dsh-llm-pi-ai'\n  config:\n    providers:\n      other:\n        displayName: Other\n"
                .as_slice(),
        ),
        (
            ConnectClientId::Pi,
            "models.json",
            br#"{"providers":{"other":{"name":"Other"}},"defaultModel":"other/current"}"#.as_slice(),
        ),

    ];

    for (tool, suffix, bytes) in cases {
        let empty_plan =
            plan_connect_client_apply(&standard_input(tool), &environment, &BTreeMap::new())
                .unwrap_or_else(|error| panic!("missing {tool:?} plan: {error:?}"));
        let path = empty_plan
            .files
            .iter()
            .find(|file| file.path.ends_with(suffix))
            .expect("target path")
            .path
            .clone();
        let existing = BTreeMap::from([(std::path::PathBuf::from(&path), bytes.to_vec())]);
        let plan = plan_connect_client_apply(&standard_input(tool), &environment, &existing)
            .unwrap_or_else(|error| panic!("valid {tool:?} plan: {error:?}"));
        let next = planned_text(&plan, suffix);

        assert!(
            next.contains("stravia") || next.contains("Stravia"),
            "{tool:?} must contain Stravia-owned configuration: {next}"
        );
        assert!(
            !plan.preview.contains("other/current"),
            "{tool:?} preview must not write a current model: {}",
            plan.preview
        );
        assert!(
            !plan.preview.contains("stravia/route-"),
            "{tool:?} preview must not write a fused provider/model key: {}",
            plan.preview
        );
    }

    let opencode = plan_connect_client_apply(
        &standard_input(ConnectClientId::Opencode),
        &environment,
        &BTreeMap::from([(
            temporary
                .path()
                .join("xdg")
                .join("opencode")
                .join("opencode.json"),
            br#"{"model":"other/current","provider":{"other":{"name":"Other"}}}"#.to_vec(),
        )]),
    )
    .expect("OpenCode plan");
    let opencode: serde_json::Value =
        serde_json::from_str(&planned_text(&opencode, "opencode.json")).expect("OpenCode JSON");
    assert_eq!(opencode["model"], "other/current");
    assert_eq!(opencode["provider"]["other"]["name"], "Other");

    let workbuddy = plan_connect_client_apply(
        &standard_input(ConnectClientId::Workbuddy),
        &environment,
        &BTreeMap::new(),
    )
    .expect("WorkBuddy plan");
    let workbuddy: serde_json::Value =
        serde_json::from_str(&planned_text(&workbuddy, "models.json")).expect("WorkBuddy JSON");
    assert_eq!(workbuddy.as_array().expect("model list").len(), 2);
    assert_eq!(workbuddy[1]["id"], "route-two");
    assert_eq!(workbuddy[1]["name"], "Friendly Two");
}

// Desktop applies the file bytes, never the copyable patch. Feed the first result back
// through the same public planner to exercise the next update with real config bytes.
fn reapply(input: &ConnectClientApplyInput, seed: &[u8]) -> Vec<u8> {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let environment = environment(temporary.path());
    let fresh = plan_connect_client_apply(input, &environment, &BTreeMap::new()).unwrap();
    let path = std::path::PathBuf::from(&fresh.paths[0]);
    assert!(path.starts_with(temporary.path()));
    let portable = preview_connect_client_apply(input).unwrap();
    assert!(portable.files.is_empty());
    let patch = portable.preview.split_once('\n').unwrap().1;
    assert_eq!(patch, fresh.preview.split_once('\n').unwrap().1);
    let written = &fresh.files[0].bytes;
    match input.tool {
        ConnectClientId::CodexCli => {
            let preview: toml::Value = toml::from_str(patch).unwrap();
            let config: toml::Value =
                toml::from_str(std::str::from_utf8(written).unwrap()).unwrap();
            assert_eq!(config, preview);
            let provider = &config["model_providers"]["stravia"];
            assert_eq!(
                provider["http_headers"]["X-Stravia-Skip-Injection"].as_str(),
                Some("web_search.query")
            );
        }
        ConnectClientId::ClaudeCode => {
            let preview: serde_json::Value = serde_json::from_str(patch).unwrap();
            let config: serde_json::Value = serde_json::from_slice(written).unwrap();
            assert_eq!(config, preview);
            assert_eq!(
                config["env"]["ANTHROPIC_CUSTOM_HEADERS"],
                "X-Stravia-Skip-Injection: web_search.query"
            );
        }
        _ => {
            let preview: serde_json::Value = serde_json::from_str(patch).unwrap();
            let config: serde_json::Value = serde_json::from_slice(written).unwrap();
            assert_eq!(config, preview);
            let options = &config["provider"]["stravia"]["options"];
            assert!(options.get("headers").is_none());
        }
    }
    assert!(!path.exists());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, seed).unwrap();
    for _ in 0..2 {
        let existing = BTreeMap::from([(path.clone(), std::fs::read(&path).unwrap())]);
        let plan = plan_connect_client_apply(input, &environment, &existing).unwrap();
        assert_eq!(plan.preview, fresh.preview, "local headers stay private");
        assert_eq!(plan.paths, fresh.paths);
        std::fs::write(&path, &plan.files[0].bytes).unwrap();
    }
    std::fs::read(path).unwrap()
}

#[test]
fn codex_reapply_keeps_provider_headers_without_copying_them_to_other_providers() {
    let input = standard_input(ConnectClientId::CodexCli);
    let seed = r#"model = "existing"
[model_providers.other]
http_headers = { X-Other = "keep" }
[model_providers.stravia]
base_url = "https://old.invalid"
env_http_headers = { X-Team = "TEAM" }
[model_providers.stravia.http_headers]
X-Stravia-Skip-Injection = "media_generation.image, history_recall"
X-Trace = "custom"
"#;
    let bytes = reapply(&input, seed.as_bytes());
    let config: toml::Value = toml::from_str(std::str::from_utf8(&bytes).unwrap()).unwrap();
    let before: toml::Value = toml::from_str(seed).unwrap();
    assert_eq!(config["model"], before["model"]);
    let providers = &config["model_providers"];
    assert_eq!(providers["other"], before["model_providers"]["other"]);
    for field in ["http_headers", "env_http_headers"] {
        assert_eq!(
            providers["stravia"][field],
            before["model_providers"]["stravia"][field]
        );
    }
    assert_eq!(
        providers["stravia"]["base_url"].as_str(),
        Some("http://127.0.0.1:7331/v1")
    );
}

#[test]
fn opencode_reapply_keeps_headers_scoped_to_the_same_provider_and_model() {
    let input = standard_input(ConnectClientId::Opencode);
    let seed = serde_json::json!({
        "model": "other/current",
        "plugin": ["local-plugin"],
        "provider": {
            "other": {"options": {"headers": {"X-Other": "keep"}}},
            "stravia": {
                "options": {"apiKey": "old", "headers": {
                    "x-stravia-skip-injection": "media_generation.image", "X-Trace": "custom"
                }},
                "models": {
                    "route-one": {"headers": {"X-Stravia-Skip-Injection": "web_search.query"}},
                    "stale": {"headers": {"X-Old": "stale"}}
                }
            }
        }
    });
    let bytes = reapply(&input, &serde_json::to_vec(&seed).unwrap());
    let config: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(config["model"], seed["model"]);
    assert_eq!(config["plugin"], seed["plugin"]);
    assert_eq!(config["provider"]["other"], seed["provider"]["other"]);
    let provider = &config["provider"]["stravia"];
    let before = &seed["provider"]["stravia"];
    assert_eq!(provider["options"]["apiKey"], input.api_key);
    assert_eq!(provider["options"]["headers"], before["options"]["headers"]);
    assert_eq!(
        provider["models"]["route-one"]["headers"],
        before["models"]["route-one"]["headers"]
    );
    assert!(provider["models"]["route-two"].get("headers").is_none());
    assert!(provider["models"].get("stale").is_none());
}

fn claude_input() -> ConnectClientApplyInput {
    let mut input = standard_input(ConnectClientId::ClaudeCode);
    input.mappings = Some(super::ClaudeModelMappings {
        default_model: "route-two".into(),
        haiku_model: "route-one".into(),
        sonnet_model: "route-two".into(),
        opus_model: "route-two".into(),
    });
    input
}

#[test]
fn claude_reapply_preserves_multiline_headers_while_refreshing_model_mappings() {
    let input = claude_input();
    let headers = "X-Team: dev\nX-Stravia-Skip-Injection: web_search.query\nX-Trace: custom";
    let seed = serde_json::json!({
        "env": {"ANTHROPIC_CUSTOM_HEADERS": headers, "ANTHROPIC_MODEL": "old"},
        "model": "existing"
    });
    let bytes = reapply(&input, &serde_json::to_vec(&seed).unwrap());
    let config: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(config["env"]["ANTHROPIC_CUSTOM_HEADERS"], headers);
    assert_eq!(config["env"]["ANTHROPIC_MODEL"], "route-two");
    assert_eq!(config["model"], "existing");
}

#[test]
fn malformed_global_config_returns_a_structured_error_without_next_bytes() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let environment = environment(temporary.path());
    for input in [
        standard_input(ConnectClientId::CodexCli),
        standard_input(ConnectClientId::Opencode),
        claude_input(),
    ] {
        let fresh = plan_connect_client_apply(&input, &environment, &BTreeMap::new()).unwrap();
        let path = std::path::PathBuf::from(&fresh.paths[0]);
        let existing = BTreeMap::from([(path.clone(), b"[broken".to_vec())]);
        let error = plan_connect_client_apply(&input, &environment, &existing)
            .expect_err("malformed config must be refused");

        assert_eq!(error.code, "parse_error");
        assert_eq!(error.path, Some(path.display().to_string()));
        assert!(!error.message.is_empty());
    }
}

#[test]
fn default_resolution_ignores_project_local_and_per_file_overrides() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut environment = environment(temporary.path());
    environment.insert(
        "OPENCODE_CONFIG".to_owned(),
        temporary
            .path()
            .join("project")
            .join("opencode.json")
            .display()
            .to_string(),
    );
    environment.insert(
        "OPENCLAW_CONFIG_PATH".to_owned(),
        temporary
            .path()
            .join("project")
            .join("openclaw.json")
            .display()
            .to_string(),
    );

    let opencode = plan_connect_client_apply(
        &standard_input(ConnectClientId::Opencode),
        &environment,
        &BTreeMap::new(),
    )
    .expect("OpenCode plan");
    let openclaw = plan_connect_client_apply(
        &standard_input(ConnectClientId::Openclaw),
        &environment,
        &BTreeMap::new(),
    )
    .expect("OpenClaw plan");

    assert_eq!(
        opencode.paths[0],
        temporary
            .path()
            .join(".config")
            .join("opencode")
            .join("opencode.json")
            .display()
            .to_string()
    );
    assert_eq!(
        openclaw.paths[0],
        temporary
            .path()
            .join(".openclaw")
            .join("openclaw.json")
            .display()
            .to_string()
    );
}

#[test]
fn all_non_claude_clients_target_responses_and_avoid_compatible_protocols() {
    let non_claude_clients = [
        ConnectClientId::CodexCli,
        ConnectClientId::Opencode,
        ConnectClientId::Openclaw,
        ConnectClientId::HermesAgent,
        ConnectClientId::Trae,
        ConnectClientId::Workbuddy,
        ConnectClientId::Zcode,
        ConnectClientId::DeepseekHarness,
        ConnectClientId::Pi,
    ];
    for tool in non_claude_clients {
        let plan = preview_connect_client_apply(&standard_input(tool))
            .unwrap_or_else(|error| panic!("preview failed for {tool:?}: {error:?}"));
        for forbidden in [
            "openai-completions",
            "openai-compatible",
            "openai-chat-completions",
            "chat_completions",
            "/chat/completions",
        ] {
            assert!(
                !plan.preview.contains(forbidden),
                "{tool:?} preview must not emit compatible protocol token `{forbidden}`:\n{}",
                plan.preview
            );
        }
    }

    let mut openclaw_input = standard_input(ConnectClientId::Openclaw);
    openclaw_input.models = vec![
        ConnectClientModel {
            supported_thinking_levels: vec!["off".to_owned(), "high".to_owned()],
            ..model("reasoning-model", "Reasoning")
        },
        ConnectClientModel {
            supported_thinking_levels: vec!["off".to_owned()],
            ..model("off-only-model", "Off Only")
        },
        ConnectClientModel {
            supported_thinking_levels: vec![],
            ..model("plain-model", "Plain")
        },
    ];
    let openclaw_plan = preview_connect_client_apply(&openclaw_input).expect("OpenClaw preview");
    let (_, openclaw_body) = openclaw_plan.preview.split_once('\n').expect("path header");
    let openclaw: serde_json::Value = serde_json::from_str(openclaw_body).expect("OpenClaw JSON");
    let openclaw_provider = &openclaw["models"]["providers"]["stravia"];
    assert_eq!(openclaw_provider["api"], "openai-responses");
    assert_eq!(openclaw_provider["baseUrl"], "http://127.0.0.1:7331/v1");
    assert_eq!(openclaw_provider["models"][0]["reasoning"], true);
    assert_eq!(openclaw_provider["models"][1]["reasoning"], false);
    assert_eq!(openclaw_provider["models"][2]["reasoning"], false);
    for model in openclaw_provider["models"]
        .as_array()
        .expect("OpenClaw models")
    {
        assert_eq!(model["compat"]["supportsResponsesContinuation"], true);
    }

    let hermes_plan = preview_connect_client_apply(&standard_input(ConnectClientId::HermesAgent))
        .expect("Hermes preview");
    let (_, hermes_yaml) = hermes_plan
        .preview
        .split_once("\n# ~/.hermes/config.yaml\n")
        .expect("Hermes config section");
    let hermes: serde_json::Value = serde_saphyr::from_str(hermes_yaml).expect("Hermes YAML");
    assert_eq!(
        hermes["providers"]["stravia"]["transport"],
        "codex_responses"
    );
    assert_eq!(
        hermes["providers"]["stravia"]["api"],
        "http://127.0.0.1:7331/v1"
    );

    let trae_plan =
        preview_connect_client_apply(&standard_input(ConnectClientId::Trae)).expect("TRAE preview");
    let (_, trae_yaml) = trae_plan.preview.split_once('\n').expect("path header");
    let trae: serde_json::Value = serde_saphyr::from_str(trae_yaml).expect("TRAE YAML");
    assert_eq!(trae["model_providers"]["stravia"]["provider"], "openai");
    assert_eq!(
        trae["model_providers"]["stravia"]["base_url"],
        "http://127.0.0.1:7331/v1"
    );

    let workbuddy_plan = preview_connect_client_apply(&standard_input(ConnectClientId::Workbuddy))
        .expect("WorkBuddy preview");
    let (_, workbuddy_body) = workbuddy_plan
        .preview
        .split_once('\n')
        .expect("path header");
    let workbuddy: serde_json::Value =
        serde_json::from_str(workbuddy_body).expect("WorkBuddy JSON");
    for entry in workbuddy.as_array().expect("WorkBuddy model array") {
        assert_eq!(entry["vendor"], "Stravia");
        assert_eq!(entry["api"], "openai-responses");
        assert_eq!(entry["url"], "http://127.0.0.1:7331/v1");
        assert_eq!(entry["useCustomProtocol"], false);
    }

    let zcode_plan = preview_connect_client_apply(&standard_input(ConnectClientId::Zcode))
        .expect("ZCode preview");
    assert_eq!(zcode_plan.paths, vec!["~/.zcode/v2/provider_config.json"]);
    let (_, zcode_body) = zcode_plan.preview.split_once('\n').expect("path header");
    let zcode: serde_json::Value = serde_json::from_str(zcode_body).expect("ZCode JSON");
    assert_eq!(zcode["schemaVersion"], 1);
    let zcode_rule = &zcode["config"]["providerConfigRules"]["providerRules"][0];
    assert_eq!(zcode_rule["providerId"], "custom:stravia");
    assert_eq!(zcode_rule["config"]["api"]["type"], "openai-responses");
    assert_eq!(
        zcode_rule["config"]["api"]["baseUrl"],
        "http://127.0.0.1:7331/v1"
    );
    assert_eq!(
        zcode_rule["config"]["personalModelIds"],
        serde_json::json!(["route-one", "route-two"])
    );
    let zcode_model_rules = zcode["config"]["modelConfigRules"]["providerModelRules"]
        .as_array()
        .expect("ZCode model rules");
    assert_eq!(zcode_model_rules.len(), 2);
    assert_eq!(zcode_model_rules[0]["providerId"], "custom:stravia");
    assert_eq!(zcode_model_rules[0]["modelId"], "route-one");
    assert_eq!(
        zcode_model_rules[0]["config"]["properties"]["contextWindow"],
        200_000
    );
    assert_eq!(
        zcode_model_rules[0]["config"]["properties"]["inputFormat"]["supportsImage"],
        true
    );
}

#[test]
fn reapplying_legacy_compatible_client_configs_upgrades_to_responses() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut env = environment(temporary.path());
    let openclaw_dir = temporary.path().join("openclaw");
    let hermes_dir = temporary.path().join("hermes");
    env.insert(
        "OPENCLAW_STATE_DIR".to_owned(),
        openclaw_dir.display().to_string(),
    );
    env.insert("HERMES_HOME".to_owned(), hermes_dir.display().to_string());

    let openclaw_path = openclaw_dir.join("openclaw.json");
    let openclaw_existing = BTreeMap::from([(
        openclaw_path,
        br#"{"models":{"providers":{"other":{"api":"openai-completions","baseUrl":"https://other.invalid/v1"},"stravia":{"api":"openai-completions","baseUrl":"http://old/v1","models":[]}}}}"#
            .to_vec(),
    )]);
    let openclaw_plan = plan_connect_client_apply(
        &standard_input(ConnectClientId::Openclaw),
        &env,
        &openclaw_existing,
    )
    .expect("OpenClaw upgrade plan");
    let openclaw: serde_json::Value =
        serde_json::from_str(&planned_text(&openclaw_plan, "openclaw.json"))
            .expect("OpenClaw JSON");
    assert_eq!(
        openclaw["models"]["providers"]["stravia"]["api"],
        "openai-responses"
    );
    assert_eq!(
        openclaw["models"]["providers"]["other"]["api"],
        "openai-completions"
    );

    let hermes_path = hermes_dir.join("config.yaml");
    let hermes_existing = BTreeMap::from([(
        hermes_path,
        b"providers:\n  other:\n    api: https://other.invalid/v1\n    transport: chat_completions\n  stravia:\n    api: http://old/v1\n    transport: chat_completions\n"
            .to_vec(),
    )]);
    let hermes_plan = plan_connect_client_apply(
        &standard_input(ConnectClientId::HermesAgent),
        &env,
        &hermes_existing,
    )
    .expect("Hermes upgrade plan");
    let hermes: serde_json::Value =
        serde_saphyr::from_str(&planned_text(&hermes_plan, "config.yaml")).expect("Hermes YAML");
    assert_eq!(
        hermes["providers"]["stravia"]["transport"],
        "codex_responses"
    );
    assert_eq!(
        hermes["providers"]["other"]["transport"],
        "chat_completions"
    );

    let workbuddy_path = temporary.path().join(".workbuddy").join("models.json");
    let workbuddy_existing = BTreeMap::from([(
        workbuddy_path,
        br#"[{"id":"other","vendor":"Custom","url":"https://other.invalid/v1/chat/completions"},{"id":"route-one","vendor":"Stravia","url":"http://old/v1/chat/completions"}]"#
            .to_vec(),
    )]);
    let workbuddy_plan = plan_connect_client_apply(
        &standard_input(ConnectClientId::Workbuddy),
        &env,
        &workbuddy_existing,
    )
    .expect("WorkBuddy upgrade plan");
    let workbuddy: serde_json::Value =
        serde_json::from_str(&planned_text(&workbuddy_plan, "models.json"))
            .expect("WorkBuddy JSON");
    let entries = workbuddy.as_array().expect("WorkBuddy models");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["vendor"], "Custom");
    assert_eq!(
        entries[0]["url"],
        "https://other.invalid/v1/chat/completions"
    );
    for stravia_entry in &entries[1..] {
        assert_eq!(stravia_entry["vendor"], "Stravia");
        assert_eq!(stravia_entry["api"], "openai-responses");
        assert_eq!(stravia_entry["url"], "http://127.0.0.1:7331/v1");
    }

    let zcode_path = temporary
        .path()
        .join(".zcode")
        .join("v2")
        .join("provider_config.json");
    let zcode_existing = BTreeMap::from([(
        zcode_path,
        br#"{"schemaVersion":1,"config":{"providerConfigRules":{"providerRules":[{"providerId":"custom:other","providerName":"Other","enabled":true,"config":{"group":"standard-personal","access":{"type":"api-key","apiKey":"other-key"},"api":{"type":"openai-chat-completions","baseUrl":"https://other.invalid/v1"},"personalModelIds":["other-model"]}},{"providerId":"custom:stravia","providerName":"Stravia","enabled":true,"config":{"group":"standard-personal","access":{"type":"api-key","apiKey":"old-key"},"api":{"type":"openai-chat-completions","baseUrl":"http://old/v1"},"personalModelIds":["stale"]}}]},"modelConfigRules":{"providerModelRules":[{"providerId":"custom:other","modelId":"other-model","config":{"properties":{"contextWindow":64000}}}],"manualProviderModelRules":[{"providerId":"custom:other","modelId":"manual-other","config":{"properties":{"contextWindow":32000}}},{"providerId":"custom:stravia","modelId":"route-one","config":{"properties":{"contextWindow":16000}}}]},"defaultModelSelection":{"providerId":"custom:other","modelId":"other-model"}}}"#
            .to_vec(),
    )]);
    let zcode_plan = plan_connect_client_apply(
        &standard_input(ConnectClientId::Zcode),
        &env,
        &zcode_existing,
    )
    .expect("ZCode upgrade plan");
    let zcode: serde_json::Value =
        serde_json::from_str(&planned_text(&zcode_plan, "provider_config.json"))
            .expect("ZCode JSON");
    let provider_rules = zcode["config"]["providerConfigRules"]["providerRules"]
        .as_array()
        .expect("providerRules");
    assert_eq!(provider_rules.len(), 2);
    assert_eq!(provider_rules[0]["providerId"], "custom:other");
    assert_eq!(
        provider_rules[0]["config"]["api"]["type"],
        "openai-chat-completions"
    );
    assert_eq!(provider_rules[1]["providerId"], "custom:stravia");
    assert_eq!(
        provider_rules[1]["config"]["api"]["type"],
        "openai-responses"
    );
    assert_eq!(
        provider_rules[1]["config"]["api"]["baseUrl"],
        "http://127.0.0.1:7331/v1"
    );
    let manual_rules = zcode["config"]["modelConfigRules"]["manualProviderModelRules"]
        .as_array()
        .expect("manualProviderModelRules");
    assert_eq!(manual_rules.len(), 1);
    assert_eq!(manual_rules[0]["providerId"], "custom:other");
    let smart_rules = zcode["config"]["modelConfigRules"]["providerModelRules"]
        .as_array()
        .expect("providerModelRules");
    assert_eq!(smart_rules.len(), 3);
    assert_eq!(smart_rules[0]["providerId"], "custom:other");
    assert_eq!(
        zcode["config"]["defaultModelSelection"],
        serde_json::json!({ "providerId": "custom:other", "modelId": "other-model" })
    );
}
