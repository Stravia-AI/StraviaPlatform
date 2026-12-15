use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};
use toml::{Table as TomlTable, Value as TomlValue};

use super::support::{
    ConfigPaths, configured_root, ensure_toml_table, error, input_modalities, parse_toml,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan, ConnectClientModel,
    PlannedConnectClientFile,
};

const SKIP_INJECTION_HEADER: &str = "X-Stravia-Skip-Injection";
const DEFAULT_SKIP_INJECTION: &str = "web_search.query";

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [config_path] = paths.resolve(["~/.codex/config.toml"], |environment| {
        Ok([configured_root(environment, "CODEX_HOME", ".codex")?.join("config.toml")])
    })?;
    let mut document = parse_toml(&config_path, existing_files.get(&config_path))?;
    let host = input.host.trim_end_matches('/');
    let mut provider = TomlTable::from_iter([
        (
            "name".to_owned(),
            TomlValue::String("Stravia Gateway".to_owned()),
        ),
        (
            "base_url".to_owned(),
            TomlValue::String(format!("{host}/v1")),
        ),
        (
            "wire_api".to_owned(),
            TomlValue::String("responses".to_owned()),
        ),
        (
            "experimental_bearer_token".to_owned(),
            TomlValue::String(input.api_key.clone()),
        ),
        // Codex CLI 与 ChatGPT 桌面端共用 `~/.codex/config.toml`，均带同一个 Bearer 实时拉取目录。
        (
            "model_catalog_url".to_owned(),
            TomlValue::String(format!("{host}/codex/models")),
        ),
        // WebSocket 传输同时让 Codex 用 `previous_response_id` 增量续写。
        ("supports_websockets".to_owned(), TomlValue::Boolean(true)),
    ]);
    // Codex 只在 provider 级别声明远程压缩，无法按模型开关：仅当目录里的每个模型都
    // 明确支持 V2 时才启用，避免 Codex 对不合格模型发出注定失败的压缩请求。
    let mut codex_models = input
        .models
        .iter()
        .filter(|model| {
            !matches!(
                model.purpose,
                Some(
                    crate::db::models::RoutePurpose::ImageGeneration
                        | crate::db::models::RoutePurpose::WebSearch
                        | crate::db::models::RoutePurpose::AudioSpeech
                        | crate::db::models::RoutePurpose::AudioTranscription
                )
            )
        })
        .peekable();
    if codex_models.peek().is_some() && codex_models.all(|model| model.supports_remote_compaction) {
        provider.insert(
            "capabilities".to_owned(),
            TomlValue::Table(TomlTable::from_iter([(
                "remote_compaction".to_owned(),
                TomlValue::String("v2".to_owned()),
            )])),
        );
    }
    let table = document
        .as_table_mut()
        .expect("parse_toml always returns a TOML table");
    table.insert(
        "model_provider".to_owned(),
        TomlValue::String("stravia".to_owned()),
    );
    // 静态目录优先于 `model_catalog_url`；移除历史残留指针以恢复实时发现。
    table.remove("model_catalog_json");
    // ChatGPT 桌面端启动时会通过运行时 RPC 下发 `api_key_model_discovery = false`，
    // 仅显式写入 `[features]` 表才能进入 codex-core 的 `protected_feature_keys` 免疫覆写。
    let features = ensure_toml_table(table, "features")?;
    features.insert(
        "api_key_model_discovery".to_owned(),
        TomlValue::Boolean(true),
    );
    let providers = ensure_toml_table(table, "model_providers")?;
    // 刷新受管字段（含移除过期 capabilities）并保留用户自定义请求头；仅在用户尚未
    // 配置 `X-Stravia-Skip-Injection` 时补入默认值。
    let stravia = ensure_toml_table(providers, "stravia")?;
    stravia.retain(|key, _| key == "http_headers" || key == "env_http_headers");
    stravia.extend(provider.clone());
    let env_has_skip = optional_toml_table(stravia, "env_http_headers")?.is_some_and(|headers| {
        headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case(SKIP_INJECTION_HEADER))
    });
    let http_has_skip = optional_toml_table(stravia, "http_headers")?.is_some_and(|headers| {
        headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case(SKIP_INJECTION_HEADER))
    });
    if !env_has_skip && !http_has_skip {
        let http_headers = ensure_toml_table(stravia, "http_headers")?;
        http_headers.insert(
            SKIP_INJECTION_HEADER.to_owned(),
            TomlValue::String(DEFAULT_SKIP_INJECTION.to_owned()),
        );
    }

    let config_bytes = toml::to_string_pretty(&document)
        .map_err(|cause| error("serialize_error", cause.to_string(), Some(&config_path)))?
        .into_bytes();

    provider.insert(
        "http_headers".to_owned(),
        TomlValue::Table(TomlTable::from_iter([(
            SKIP_INJECTION_HEADER.to_owned(),
            TomlValue::String(DEFAULT_SKIP_INJECTION.to_owned()),
        )])),
    );
    let preview_table = TomlTable::from_iter([
        (
            "model_provider".to_owned(),
            TomlValue::String("stravia".to_owned()),
        ),
        (
            "features".to_owned(),
            TomlValue::Table(TomlTable::from_iter([(
                "api_key_model_discovery".to_owned(),
                TomlValue::Boolean(true),
            )])),
        ),
        (
            "model_providers".to_owned(),
            TomlValue::Table(TomlTable::from_iter([(
                "stravia".to_owned(),
                TomlValue::Table(provider),
            )])),
        ),
    ]);
    let preview_document = TomlValue::Table(preview_table);
    let preview_toml = toml::to_string_pretty(&preview_document)
        .map_err(|cause| error("serialize_error", cause.to_string(), Some(&config_path)))?;
    let path = config_path.display().to_string();
    let root = config_path
        .parent()
        .expect("global config path has a parent")
        .display()
        .to_string();
    Ok(ConnectClientApplyPlan {
        downloads: Vec::new(),
        preview: format!("# {path}\n{preview_toml}"),
        files: vec![PlannedConnectClientFile {
            path: path.clone(),
            bytes: config_bytes,
            root,
        }],
        paths: vec![path],
    })
}

/// Codex `model_catalog_url`（`GET /codex/models`）返回的目录体（`{"models": [ModelInfo, ...]}`）。
///
/// 仅包含文字对话模型；`priority` 按过滤后的顺序递增，Codex / ChatGPT 桌面端据此排序选择器。
pub fn codex_catalog(
    models: &[ConnectClientModel],
    transparent_image_input_enabled: bool,
) -> JsonValue {
    let models = models
        .iter()
        .filter(|model| {
            !matches!(
                model.purpose,
                Some(
                    crate::db::models::RoutePurpose::ImageGeneration
                        | crate::db::models::RoutePurpose::WebSearch
                        | crate::db::models::RoutePurpose::AudioSpeech
                        | crate::db::models::RoutePurpose::AudioTranscription
                )
            )
        })
        .enumerate()
        .map(|(priority, model)| {
            let levels = model
                .supported_thinking_levels
                .iter()
                .map(|level| {
                    let effort = if level == "off" { "none" } else { level };
                    json!({
                        "effort": effort,
                        "description": thinking_level_description(level),
                    })
                })
                .collect::<Vec<_>>();
            let default_level = model
                .default_thinking_level
                .as_deref()
                .filter(|level| *level != "off");
            let mut entry = JsonMap::from_iter([
                ("slug".to_owned(), json!(model.model_id)),
                ("display_name".to_owned(), json!(model.display_name)),
                ("description".to_owned(), JsonValue::Null),
                ("default_reasoning_level".to_owned(), json!(default_level)),
                ("supported_reasoning_levels".to_owned(), json!(levels)),
                ("shell_type".to_owned(), json!("unified_exec")),
                ("visibility".to_owned(), json!("list")),
                ("supported_in_api".to_owned(), json!(true)),
                ("prefer_websockets".to_owned(), json!(true)),
                ("priority".to_owned(), json!(priority)),
                ("availability_nux".to_owned(), JsonValue::Null),
                ("upgrade".to_owned(), JsonValue::Null),
                (
                    "base_instructions".to_owned(),
                    json!(
                        "You are a coding agent running in Codex. Follow the user's instructions and use the available tools to complete the task."
                    ),
                ),
                ("support_verbosity".to_owned(), json!(false)),
                ("default_verbosity".to_owned(), JsonValue::Null),
                ("apply_patch_tool_type".to_owned(), JsonValue::Null),
                (
                    "truncation_policy".to_owned(),
                    json!({ "mode": "bytes", "limit": 10_000 }),
                ),
                ("supports_parallel_tool_calls".to_owned(), json!(false)),
                ("experimental_supported_tools".to_owned(), json!([])),
                (
                    "input_modalities".to_owned(),
                    json!(input_modalities(model, transparent_image_input_enabled)),
                ),
            ]);
            if let Some(context_window) = model.context_window {
                entry.insert("context_window".to_owned(), json!(context_window));
            }
            JsonValue::Object(entry)
        })
        .collect::<Vec<_>>();
    json!({ "models": models })
}

fn optional_toml_table<'a>(
    parent: &'a TomlTable,
    key: &str,
) -> Result<Option<&'a TomlTable>, ConnectClientApplyError> {
    parent
        .get(key)
        .map(|value| {
            value
                .as_table()
                .ok_or_else(|| error("merge_error", format!("`{key}` must be a table"), None))
        })
        .transpose()
}

fn thinking_level_description(level: &str) -> &str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Minimal reasoning effort",
        "low" => "Low reasoning effort",
        "medium" => "Medium reasoning effort",
        "high" => "High reasoning effort",
        "xhigh" => "Extra high reasoning effort",
        "max" => "Maximum reasoning effort",
        _ => "Reasoning effort",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use toml::Value as TomlValue;

    use super::codex_catalog;
    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{
        ConnectClientApplyInput, ConnectClientId, ConnectClientModel, plan_connect_client_apply,
        preview_connect_client_apply,
    };

    #[test]
    fn codex_plan_uses_codex_home_and_preserves_current_model() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let codex_home = temporary.path().join("relocated-codex");
        let mut environment = environment(temporary.path());
        environment.insert("CODEX_HOME".to_owned(), codex_home.display().to_string());
        let config_path = codex_home.join("config.toml");
        let existing = BTreeMap::from([(
            config_path.clone(),
            br#"model = "existing-model"
web_search = "live"
model_catalog_json = "other-catalog.json"

[features]
custom_flag = true

[history]
persistence = "save-all"

[model_providers.other]
name = "Other"
"#
            .to_vec(),
        )]);
        let input = ConnectClientApplyInput {
            tool: ConnectClientId::CodexCli,
            host: "http://127.0.0.1:5174".to_owned(),
            api_key: "sk-client".to_owned(),
            models: vec![
                model("route-one", "Route One"),
                model("route-two", "Friendly Two"),
            ],
            transparent_image_input_enabled: false,
            omp: None,
            mappings: None,
        };

        let plan = plan_connect_client_apply(&input, &environment, &existing).expect("valid plan");

        assert_eq!(plan.paths, vec![config_path.display().to_string()]);
        let config = plan
            .files
            .iter()
            .find(|file| file.path == config_path.display().to_string())
            .expect("Codex config file");
        assert_eq!(plan.files.len(), 1);
        let document =
            toml::from_str::<TomlValue>(std::str::from_utf8(&config.bytes).expect("UTF-8 TOML"))
                .expect("valid TOML");
        assert_eq!(document["model"].as_str(), Some("existing-model"));
        assert_eq!(document["web_search"].as_str(), Some("live"));
        assert_eq!(document["model_provider"].as_str(), Some("stravia"));
        // 静态目录优先于 `model_catalog_url`，必须被移除，实时目录才会生效。
        assert!(document.get("model_catalog_json").is_none());
        assert_eq!(
            document["features"]["api_key_model_discovery"].as_bool(),
            Some(true)
        );
        assert_eq!(document["features"]["custom_flag"].as_bool(), Some(true));
        assert_eq!(
            document["history"]["persistence"].as_str(),
            Some("save-all")
        );
        assert_eq!(
            document["model_providers"]["other"]["name"].as_str(),
            Some("Other")
        );
        let provider = &document["model_providers"]["stravia"];
        assert_eq!(provider["name"].as_str(), Some("Stravia Gateway"));
        assert_eq!(
            provider["base_url"].as_str(),
            Some("http://127.0.0.1:5174/v1")
        );
        assert_eq!(provider["wire_api"].as_str(), Some("responses"));
        assert_eq!(
            provider["experimental_bearer_token"].as_str(),
            Some("sk-client")
        );
        assert!(provider.get("env_key").is_none());
        assert_eq!(
            provider["model_catalog_url"].as_str(),
            Some("http://127.0.0.1:5174/codex/models")
        );
        assert_eq!(provider["supports_websockets"].as_bool(), Some(true));
        assert_eq!(
            provider["http_headers"]["X-Stravia-Skip-Injection"].as_str(),
            Some("web_search.query")
        );
        // 目录里的模型没有全部支持远程压缩，provider 不声明该能力。
        assert!(provider.get("capabilities").is_none());
        let preview: TomlValue = toml::from_str(&plan.preview).expect("preview is copyable TOML");
        assert!(preview.get("web_search").is_none());
        assert!(
            preview["model_providers"]["stravia"]
                .get("web_search")
                .is_none()
        );
        assert_eq!(
            preview["model_providers"]["stravia"]["http_headers"]["X-Stravia-Skip-Injection"]
                .as_str(),
            Some("web_search.query")
        );
        assert_eq!(
            preview["features"]["api_key_model_discovery"].as_bool(),
            Some(true)
        );
        assert!(preview["features"].get("custom_flag").is_none());
        assert!(!plan.preview.contains("model ="));
        assert!(plan.preview.contains("model_provider = \"stravia\""));
        assert!(
            plan.preview
                .contains("experimental_bearer_token = \"sk-client\"")
        );
        assert!(
            plan.preview
                .contains("model_catalog_url = \"http://127.0.0.1:5174/codex/models\"")
        );
    }

    #[test]
    fn codex_plan_rejects_non_table_features_field() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let config_path = temporary.path().join(".codex").join("config.toml");
        let existing = BTreeMap::from([(config_path, br#"features = "invalid""#.to_vec())]);

        let error = plan_connect_client_apply(
            &standard_input(ConnectClientId::CodexCli),
            &environment,
            &existing,
        )
        .expect_err("non-table features must fail with merge_error");
        assert_eq!(error.code, "merge_error");
    }

    #[test]
    fn codex_catalog_filters_image_routes_and_projects_modalities_and_reasoning() {
        let mut models = vec![
            ConnectClientModel {
                purpose: Some(crate::db::models::RoutePurpose::ImageGeneration),
                ..model("image-only", "Image only")
            },
            model("route-one", "Route One"),
            model("route-two", "Friendly Two"),
        ];
        models[1].supported_thinking_levels = vec!["off".to_owned(), "high".to_owned()];
        models[1].default_thinking_level = Some("high".to_owned());
        models[2].supports_image_input = false;

        let catalog = codex_catalog(&models, true);
        let entries = catalog["models"].as_array().expect("models");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry["slug"].as_str().expect("slug"))
                .collect::<Vec<_>>(),
            ["route-one", "route-two"]
        );
        assert_eq!(entries[0]["priority"], 0);
        assert_eq!(entries[1]["priority"], 1);
        assert_eq!(entries[0]["display_name"], "Route One");
        assert_eq!(entries[0]["default_reasoning_level"], "high");
        assert_eq!(
            entries[0]["supported_reasoning_levels"][0]["effort"],
            "none"
        );
        assert_eq!(entries[0]["context_window"], 200_000);
        assert_eq!(
            entries[1]["input_modalities"],
            serde_json::json!(["text", "image"])
        );
    }

    /// Codex 只能在 provider 级声明远程压缩：目录里全部（文本）模型都支持才写 V2，
    /// 任一不支持就整体不写；图片输出 Route 不会出现在 Codex 目录里，不参与判断。
    #[test]
    fn codex_declares_remote_compaction_only_when_every_catalog_model_supports_it() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let apply = |models: Vec<ConnectClientModel>| {
            let input = ConnectClientApplyInput {
                tool: ConnectClientId::CodexCli,
                host: "http://127.0.0.1:5174/".to_owned(),
                api_key: "sk-client".to_owned(),
                models,
                transparent_image_input_enabled: false,
                omp: None,
                mappings: None,
            };
            let plan = plan_connect_client_apply(&input, &environment, &BTreeMap::new())
                .expect("valid plan");
            let document = toml::from_str::<TomlValue>(
                std::str::from_utf8(&plan.files[0].bytes).expect("UTF-8 TOML"),
            )
            .expect("valid TOML");
            document["model_providers"]["stravia"].clone()
        };
        let capable = |id: &str| ConnectClientModel {
            supports_remote_compaction: true,
            ..model(id, id)
        };

        let all_capable = apply(vec![capable("a"), capable("b")]);
        assert_eq!(
            all_capable["capabilities"]["remote_compaction"].as_str(),
            Some("v2")
        );
        // host 末尾的斜杠不会进入目录地址。
        assert_eq!(
            all_capable["model_catalog_url"].as_str(),
            Some("http://127.0.0.1:5174/codex/models")
        );

        let mixed = apply(vec![capable("a"), model("b", "b")]);
        assert!(mixed.get("capabilities").is_none());

        let image_route = ConnectClientModel {
            purpose: Some(crate::db::models::RoutePurpose::ImageGeneration),
            ..model("image", "image")
        };
        let tts_route = ConnectClientModel {
            purpose: Some(crate::db::models::RoutePurpose::AudioSpeech),
            ..model("tts", "tts")
        };
        let stt_route = ConnectClientModel {
            purpose: Some(crate::db::models::RoutePurpose::AudioTranscription),
            ..model("stt", "stt")
        };
        let search_route = ConnectClientModel {
            purpose: Some(crate::db::models::RoutePurpose::WebSearch),
            ..model("search", "search")
        };
        let with_non_inference = apply(vec![
            capable("a"),
            image_route.clone(),
            tts_route.clone(),
            stt_route.clone(),
            search_route.clone(),
        ]);
        assert_eq!(
            with_non_inference["capabilities"]["remote_compaction"].as_str(),
            Some("v2")
        );

        // 目录里只有非推理 Route（Codex 看不到任何模型）时不声明任何压缩能力。
        assert!(
            apply(vec![
                image_route.clone(),
                tts_route.clone(),
                stt_route.clone(),
                search_route.clone()
            ])
            .get("capabilities")
            .is_none()
        );

        let catalog = codex_catalog(
            &[
                model("chat", "Chat"),
                image_route,
                tts_route,
                stt_route,
                search_route,
            ],
            false,
        );
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .expect("models")
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert_eq!(slugs, vec!["chat"]);
    }

    #[test]
    fn codex_catalog_uses_saved_defaults_without_selecting_global_effort() {
        let cases = [
            (Some("high"), vec!["medium", "high"], Some("high")),
            (Some("xhigh"), vec!["medium", "xhigh"], Some("xhigh")),
            (Some("off"), vec!["off", "medium"], None),
            (None, vec!["medium", "high"], None),
            (None, vec!["low", "high"], None),
            (Some("high"), vec!["low"], Some("high")),
        ];
        let mut input = standard_input(ConnectClientId::CodexCli);
        input.models = cases
            .iter()
            .enumerate()
            .map(|(index, (default, supported, _))| {
                let mut model = model(&format!("route-{index}"), "Route");
                model.default_thinking_level = default.map(str::to_owned);
                model.supported_thinking_levels =
                    supported.iter().map(|level| (*level).to_owned()).collect();
                model
            })
            .collect();
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join(".codex").join("config.toml");
        let existing = BTreeMap::from([(
            path,
            b"model = 'other/current'\nmodel_reasoning_effort = 'low'\n".to_vec(),
        )]);
        let plan = plan_connect_client_apply(&input, &environment(temporary.path()), &existing)
            .expect("Codex plan");
        let config: TomlValue =
            toml::from_str(&planned_text(&plan, "config.toml")).expect("Codex TOML");
        assert_eq!(config["model"].as_str(), Some("other/current"));
        assert_eq!(config["model_reasoning_effort"].as_str(), Some("low"));
        let catalog = codex_catalog(&input.models, false);
        for (model, (_, _, expected)) in catalog["models"]
            .as_array()
            .expect("models")
            .iter()
            .zip(cases)
        {
            assert_eq!(
                model.get("default_reasoning_level"),
                Some(&serde_json::json!(expected)),
            );
            assert_eq!(
                model.get("prefer_websockets"),
                Some(&serde_json::json!(true)),
            );
        }
    }

    #[test]
    fn codex_preview_points_at_the_live_catalog_url() {
        let input = standard_input(ConnectClientId::CodexCli);
        let plan = preview_connect_client_apply(&input).expect("portable preview");
        let config = plan
            .preview
            .strip_prefix("# ~/.codex/config.toml\n")
            .expect("single copyable config section");
        let config: TomlValue = toml::from_str(config).expect("Codex TOML");
        assert!(config.get("model_catalog_json").is_none());
        assert_eq!(
            config["features"]["api_key_model_discovery"].as_bool(),
            Some(true)
        );
        let provider = &config["model_providers"]["stravia"];
        assert_eq!(
            provider["model_catalog_url"].as_str(),
            Some(format!("{}/codex/models", input.host.trim_end_matches('/')).as_str())
        );
        assert_eq!(
            provider["experimental_bearer_token"].as_str(),
            Some(input.api_key.as_str())
        );
        assert_eq!(
            provider["http_headers"]["X-Stravia-Skip-Injection"].as_str(),
            Some("web_search.query")
        );
    }

    #[test]
    fn codex_plan_seeds_default_skip_injection_and_respects_existing_headers() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let config_path = temporary.path().join(".codex").join("config.toml");
        let input = standard_input(ConnectClientId::CodexCli);

        // 保留其他自定义请求头并补入默认避让头，且不把用户私有请求头泄露到预览中。
        let custom_only = BTreeMap::from([(
            config_path.clone(),
            br#"[model_providers.stravia.http_headers]
X-Trace = "custom"
"#
            .to_vec(),
        )]);
        let plan = plan_connect_client_apply(&input, &environment, &custom_only)
            .expect("custom header merge");
        let document: TomlValue =
            toml::from_str(&planned_text(&plan, "config.toml")).expect("valid TOML");
        let headers = document["model_providers"]["stravia"]["http_headers"]
            .as_table()
            .expect("http_headers table");
        assert_eq!(headers["X-Trace"].as_str(), Some("custom"));
        assert_eq!(
            headers["X-Stravia-Skip-Injection"].as_str(),
            Some("web_search.query")
        );
        assert!(!plan.preview.contains("X-Trace"));

        // 已有不同大小写拼写的同名头时直接保留，不写入重复键。
        let lowercase_existing = BTreeMap::from([(
            config_path.clone(),
            br#"[model_providers.stravia.http_headers]
x-stravia-skip-injection = "history_recall"
"#
            .to_vec(),
        )]);
        let plan = plan_connect_client_apply(&input, &environment, &lowercase_existing)
            .expect("case-insensitive header preservation");
        let document: TomlValue =
            toml::from_str(&planned_text(&plan, "config.toml")).expect("valid TOML");
        let headers = document["model_providers"]["stravia"]["http_headers"]
            .as_table()
            .expect("http_headers table");
        assert_eq!(headers.len(), 1);
        assert_eq!(
            headers["x-stravia-skip-injection"].as_str(),
            Some("history_recall")
        );

        // 已在 env_http_headers 中声明该头时，不再向 http_headers 补写重复默认项。
        let env_existing = BTreeMap::from([(
            config_path.clone(),
            br#"[model_providers.stravia.env_http_headers]
X-Stravia-Skip-Injection = "CUSTOM_SKIP"
"#
            .to_vec(),
        )]);
        let plan = plan_connect_client_apply(&input, &environment, &env_existing)
            .expect("env_http_headers preservation");
        let document: TomlValue =
            toml::from_str(&planned_text(&plan, "config.toml")).expect("valid TOML");
        let stravia = &document["model_providers"]["stravia"];
        assert!(stravia.get("http_headers").is_none());
        assert_eq!(
            stravia["env_http_headers"]["X-Stravia-Skip-Injection"].as_str(),
            Some("CUSTOM_SKIP")
        );

        // 非表结构的 http_headers / env_http_headers（含混用场景）都必须返回结构化 merge_error。
        for invalid in [
            "[model_providers.stravia]\nhttp_headers = \"invalid\"\n",
            "[model_providers.stravia]\nenv_http_headers = \"invalid\"\n",
            "[model_providers.stravia]\nhttp_headers = \"invalid\"\n[model_providers.stravia.env_http_headers]\nX-Stravia-Skip-Injection = \"CUSTOM_SKIP\"\n",
        ] {
            let existing = BTreeMap::from([(config_path.clone(), invalid.as_bytes().to_vec())]);
            let error = plan_connect_client_apply(&input, &environment, &existing)
                .expect_err("non-table header map must fail with merge_error");
            assert_eq!(error.code, "merge_error");
        }
    }
}
