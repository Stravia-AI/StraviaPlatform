use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, ensure_json_object_field, error, json_plan, parse_json, user_home,
};
use super::{
    ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan, ConnectClientModel,
};

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.gemini/config/config.json"], |environment| {
        Ok([user_home(environment)?
            .join(".gemini")
            .join("config")
            .join("config.json")])
    })?;

    // Antigravity 使用 hujson 读取共享配置 `~/.gemini/config/config.json`（Antigravity 客户端与
    // `agy` CLI 共用），允许注释与尾随逗号。
    let mut document = parse_json(&path, existing_files.get(&path), true)?;
    if !document.is_object() {
        return Err(error(
            "merge_error",
            "Antigravity config must contain a JSON object",
            Some(&path),
        ));
    }

    let host = input.host.trim_end_matches('/');
    let list_source = format!("{host}/antigravity/models");

    // 选用 `openai` wireProtocol：Antigravity 网关 `genai` 协议在未显式指定 `--effort` 时会
    // 默认发送 `thinkingConfig.thinkingBudget`（含非思考模型的 `0`），而 Stravia 的 Gemini
    // 入站按 ADR-0099 仅接受规范思考等级；`openai` 协议直接发送 `reasoning_effort`、流式读取
    // `reasoning_content` 并将模型 ID 放在请求体中（兼容含 `/` 的路由 ID）。
    let owned_gateway = JsonMap::from_iter([
        ("enabled".to_owned(), json!(true)),
        ("url".to_owned(), json!(host)),
        ("wireProtocol".to_owned(), json!("openai")),
        ("apiKey".to_owned(), json!(input.api_key)),
    ]);

    let gateway_object = ensure_json_object_field(&mut document, "gateway", &path)?
        .as_object_mut()
        .expect("ensure_json_object_field guarantees an object");
    gateway_object.extend(owned_gateway.clone());

    let models_object = ensure_json_object_field(&mut document, "models", &path)?
        .as_object_mut()
        .expect("ensure_json_object_field guarantees an object");
    // Tier 1 静态 `models.list` 优先级高于 Tier 2 `models.listSource`；移除历史残留的静态列表，
    // 确保 Antigravity 实时拉取 Stravia `/antigravity/models` 目录，同时保留用户自选的默认模型等字段。
    models_object.remove("list");
    models_object.insert("listSource".to_owned(), json!(list_source.clone()));

    let preview = json!({
        "gateway": JsonValue::Object(owned_gateway),
        "models": {
            "listSource": list_source,
        },
    });
    json_plan(path, document, preview)
}

/// Antigravity `models.listSource`（`GET /antigravity/models`）返回的目录体
/// （`{"list": [ModelEntry, ...]}`）。
///
/// 仅包含文字对话模型；Antigravity 客户端与 `agy` CLI 均通过同一端点实时同步模型能力。
pub fn antigravity_catalog(
    models: &[ConnectClientModel],
    transparent_image_input_enabled: bool,
) -> JsonValue {
    let list = models
        .iter()
        .filter(|model| {
            !super::excluded_from_client_config(model)
                && model.purpose != Some(crate::db::models::RoutePurpose::ImageGeneration)
        })
        .filter_map(|model| {
            let supports_thinking = model
                .supported_thinking_levels
                .iter()
                .any(|level| level != "off");
            let supports_images = model.supports_image_input || transparent_image_input_enabled;

            let mut entry = JsonMap::from_iter([
                ("modelId".to_owned(), json!(model.model_id)),
                ("displayName".to_owned(), json!(model.display_name)),
                ("supportsThinking".to_owned(), json!(supports_thinking)),
                ("supportsImages".to_owned(), json!(supports_images)),
            ]);
            if supports_thinking {
                entry.insert("supportsThoughtCirculation".to_owned(), json!(true));
            }
            let mut output = u64::from(model.output_limit());
            if let Some(window) = model.context_window.filter(|n| *n > 0) {
                entry.insert("maxTokens".into(), json!(window));
                // agy 要求至少 24k 输入余量；没有合法正输出时不发布该模型。
                output = output.min(window.checked_sub(24_000).filter(|n| *n > 0)?);
            }
            entry.insert("maxOutputTokens".into(), json!(output));
            Some(JsonValue::Object(entry))
        })
        .collect::<Vec<_>>();

    json!({ "list": list })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{
        ConnectClientId, ConnectClientModel, antigravity_catalog, plan_connect_client_apply,
        preview_connect_client_apply,
    };

    #[test]
    fn antigravity_preview_writes_shared_gateway_config_with_live_list_source() {
        let mut input = standard_input(ConnectClientId::Antigravity);
        input.host = "http://127.0.0.1:7331/".to_owned();

        let plan = preview_connect_client_apply(&input).expect("Antigravity preview");
        assert_eq!(plan.paths, vec!["~/.gemini/config/config.json"]);
        assert!(plan.files.is_empty());

        let (header, body) = plan.preview.split_once('\n').expect("path header");
        assert_eq!(header, "# ~/.gemini/config/config.json");
        let parsed: serde_json::Value = serde_json::from_str(body).expect("preview JSON");
        assert_eq!(parsed["gateway"]["enabled"], true);
        assert_eq!(parsed["gateway"]["url"], "http://127.0.0.1:7331");
        assert_eq!(parsed["gateway"]["wireProtocol"], "openai");
        assert_eq!(parsed["gateway"]["apiKey"], "sk-standard");
        assert_eq!(
            parsed["models"]["listSource"],
            "http://127.0.0.1:7331/antigravity/models"
        );
        assert!(parsed["models"].get("defaultModelId").is_none());
        assert!(parsed["models"].get("list").is_none());
    }

    #[test]
    fn antigravity_plan_merges_existing_config_preserves_user_fields_and_clears_stale_list() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let config_path = temporary
            .path()
            .join(".gemini")
            .join("config")
            .join("config.json");
        let existing = BTreeMap::from([(
            config_path.clone(),
            br#"{
  // existing user settings
  "plugins": { "swarm": { "enabled": true } },
  "gateway": {
    "enabled": false,
    "url": "https://old.example",
    "wireProtocol": "genai",
    "apiKey": "old-key",
    "customHeaders": { "X-Team": "core" },
    "routeWebFetch": true,
  },
  "models": {
    "list": [{ "modelId": "stale-static" }],
    "defaultModelId": "user-chosen-model",
    "tiers": { "pro": ["user-chosen-model"] },
  },
}"#
            .to_vec(),
        )]);

        let plan = plan_connect_client_apply(
            &standard_input(ConnectClientId::Antigravity),
            &environment,
            &existing,
        )
        .expect("merged Antigravity plan");
        assert_eq!(plan.paths, vec![config_path.display().to_string()]);
        assert_eq!(plan.files.len(), 1);
        assert_eq!(
            plan.files[0].root,
            temporary
                .path()
                .join(".gemini")
                .join("config")
                .display()
                .to_string()
        );

        let merged: serde_json::Value =
            serde_json::from_str(&planned_text(&plan, "config.json")).expect("merged JSON");
        assert_eq!(merged["plugins"]["swarm"]["enabled"], true);
        assert_eq!(merged["gateway"]["enabled"], true);
        assert_eq!(merged["gateway"]["url"], "http://127.0.0.1:7331");
        assert_eq!(merged["gateway"]["wireProtocol"], "openai");
        assert_eq!(merged["gateway"]["apiKey"], "sk-standard");
        assert_eq!(merged["gateway"]["customHeaders"]["X-Team"], "core");
        assert_eq!(merged["gateway"]["routeWebFetch"], true);
        assert_eq!(
            merged["models"]["listSource"],
            "http://127.0.0.1:7331/antigravity/models"
        );
        assert!(merged["models"].get("list").is_none());
        assert_eq!(merged["models"]["defaultModelId"], "user-chosen-model");
        assert_eq!(merged["models"]["tiers"]["pro"][0], "user-chosen-model");
    }

    #[test]
    fn antigravity_plan_refuses_malformed_or_incompatible_existing_config() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let config_path = temporary
            .path()
            .join(".gemini")
            .join("config")
            .join("config.json");

        let parse_err = plan_connect_client_apply(
            &standard_input(ConnectClientId::Antigravity),
            &environment,
            &BTreeMap::from([(config_path.clone(), b"{not valid json".to_vec())]),
        )
        .expect_err("malformed JSON must fail");
        assert_eq!(parse_err.code, "parse_error");
        assert_eq!(parse_err.path, Some(config_path.display().to_string()));

        let merge_err = plan_connect_client_apply(
            &standard_input(ConnectClientId::Antigravity),
            &environment,
            &BTreeMap::from([(config_path.clone(), br#"{"gateway":"invalid"}"#.to_vec())]),
        )
        .expect_err("non-object gateway must fail");
        assert_eq!(merge_err.code, "merge_error");
        assert_eq!(merge_err.path, Some(config_path.display().to_string()));
    }

    #[test]
    fn output_reserves_input_space_when_possible() {
        for window in [1, 23_999, 24_000] {
            let entry = ConnectClientModel {
                context_window: Some(window),
                ..model("id", "name")
            };
            assert_eq!(
                super::antigravity_catalog(&[entry], false)["list"],
                serde_json::json!([])
            );
        }
        for (window, output, expected) in [
            (Some(24_001), None, 1),
            (Some(30_000), None, 6_000),
            (Some(30_000), Some(500), 500),
            (Some(88_000), None, 64_000),
            (Some(128_000), Some(120_000), 104_000),
            (Some(128_000), Some(262_144), 104_000),
            (Some(200_000), Some(120_000), 120_000),
            (None, Some(100_000), 100_000),
            (None, None, 64_000),
        ] {
            let entry = ConnectClientModel {
                context_window: window,
                max_output_tokens: output,
                ..model("id", "name")
            };
            let catalog = super::antigravity_catalog(&[entry], false);
            assert_eq!(catalog["list"][0]["maxOutputTokens"], expected);
        }
    }

    #[test]
    fn antigravity_catalog_projects_capabilities_and_filters_non_inference_routes() {
        let models = vec![
            ConnectClientModel {
                supported_thinking_levels: vec!["off".to_owned(), "high".to_owned()],
                supports_image_input: true,
                context_window: Some(200_000),
                ..model("anthropic/claude-sonnet-4-5", "Claude Sonnet 4.5")
            },
            ConnectClientModel {
                supported_thinking_levels: vec!["off".to_owned()],
                supports_image_input: false,
                context_window: Some(64_000),
                ..model("plain-route", "Plain Route")
            },
            ConnectClientModel {
                purpose: Some(crate::db::models::RoutePurpose::ImageGeneration),
                ..model("image-gen", "Image Gen")
            },
            ConnectClientModel {
                purpose: Some(crate::db::models::RoutePurpose::WebSearch),
                ..model("web-search", "Web Search")
            },
        ];

        let catalog = antigravity_catalog(&models, false);
        let list = catalog["list"].as_array().expect("list array");
        assert_eq!(list.len(), 2);

        assert_eq!(list[0]["modelId"], "anthropic/claude-sonnet-4-5");
        assert_eq!(list[0]["displayName"], "Claude Sonnet 4.5");
        assert_eq!(list[0]["maxTokens"], 200_000);
        assert_eq!(list[0]["maxOutputTokens"], 64_000);
        assert_eq!(list[0]["supportsThinking"], true);
        assert_eq!(list[0]["supportsThoughtCirculation"], true);
        assert_eq!(list[0]["supportsImages"], true);

        assert_eq!(list[1]["modelId"], "plain-route");
        assert_eq!(list[1]["displayName"], "Plain Route");
        assert_eq!(list[1]["maxTokens"], 64_000);
        assert_eq!(list[1]["maxOutputTokens"], 40_000);
        assert_eq!(list[1]["supportsThinking"], false);
        assert!(list[1].get("supportsThoughtCirculation").is_none());
        assert_eq!(list[1]["supportsImages"], false);

        let media_catalog = antigravity_catalog(&models, true);
        assert_eq!(media_catalog["list"][1]["supportsImages"], true);
    }
}
