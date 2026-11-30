use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{
    ConfigPaths, input_modalities, insert_optional_context, parse_yaml, upsert_json_path,
    user_home, yaml_plan,
};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

/// OMP 默认每次请求只保留最近 5 张图片，超出时会改写已发送过的历史（删掉最早的图片）。
/// 改写让 Stravia 无法按严格 canonical 历史续接 Generation 父项，上游提示缓存随之失效。
/// 20 张是各上游共同可承受的上限：Anthropic 超过 20 张后会收紧单图像素限制，
/// 其余主流上游的数量上限都远高于它。
const OMP_IMAGE_COUNT_BUDGET: u64 = 20;

pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.omp/agent/models.yml"], |environment| {
        Ok([user_home(environment)?
            .join(".omp")
            .join("agent")
            .join("models.yml")])
    })?;
    let mut document = parse_yaml(&path, existing_files.get(&path))?;
    let models = input
        .models
        .iter()
        .map(|model| {
            let reasoning = model
                .supported_thinking_levels
                .iter()
                .any(|level| level != "off");
            let modalities = input_modalities(model, input.transparent_image_input_enabled);
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                ("reasoning".to_owned(), json!(reasoning)),
                ("input".to_owned(), json!(modalities)),
                // OMP 的模型 schema 支持 `preferWebsockets`；当 OMP 为自定义
                // `openai-responses` Provider 放开 WebSocket 能力时可直接启用 WS + 增量续接。
                ("preferWebsockets".to_owned(), json!(true)),
            ]);
            if modalities.contains(&"image") {
                value.insert("imageCountBudget".to_owned(), json!(OMP_IMAGE_COUNT_BUDGET));
            }
            if model.supports_remote_compaction {
                // Stravia 只支持 V2 远程压缩：普通流式 `/v1/responses` 加末尾
                // `compaction_trigger`。只有所有 Target 都明确支持该能力的模型才启用，
                // 避免客户端对不合格模型尝试已删除的 `/v1/responses/compact`。
                value.insert(
                    "remoteCompaction".to_owned(),
                    json!({ "enabled": true, "v2StreamingEnabled": true }),
                );
            }
            if reasoning {
                let levels = model
                    .supported_thinking_levels
                    .iter()
                    .filter(|level| level.as_str() != "off")
                    .collect::<Vec<_>>();
                let mut thinking = JsonMap::from_iter([
                    ("mode".to_owned(), json!("effort")),
                    ("efforts".to_owned(), json!(levels)),
                ]);
                if let Some(default_level) = model
                    .default_thinking_level
                    .as_deref()
                    .filter(|level| *level != "off")
                {
                    thinking.insert("defaultLevel".to_owned(), json!(default_level));
                }
                value.insert("thinking".to_owned(), JsonValue::Object(thinking));
            }
            insert_optional_context(&mut value, model, "contextWindow");
            JsonValue::Object(value)
        })
        .collect::<Vec<_>>();
    // OMP 对自定义 Responses 模型默认不发 `strict`，上游会把省略当作自动严格化并把
    // 可选参数改成必填；同时默认仅对官方端点开启 `previous_response_id` 续接。
    // 显式声明后 OMP 会发送适配后的 `strict: true`，并在多轮请求中携带 `store: true`
    // 与 `previous_response_id` 增量输入。
    let provider = json!({
        "baseUrl": format!("{}/v1", input.host.trim_end_matches('/')),
        "apiKey": input.api_key,
        "api": "openai-responses",
        "authHeader": true,
        "compat": {
            "supportsStrictMode": true,
            "statefulResponses": true,
        },
        "models": models,
    });
    upsert_json_path(
        &mut document,
        &["providers", "stravia"],
        provider.clone(),
        &path,
    )?;
    yaml_plan(
        path,
        document,
        json!({ "providers": { "stravia": provider } }),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::connect_client_apply::tests::{environment, model, planned_text, standard_input};
    use crate::connect_client_apply::{
        ConnectClientApplyInput, ConnectClientId, plan_connect_client_apply,
        preview_connect_client_apply,
    };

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
        let models = defaults
            .iter()
            .enumerate()
            .map(|(index, default)| serde_json::json!({
                "modelId": format!("route-{index}"),
                "displayName": format!("Route {index}"),
                "supportedThinkingLevels": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "defaultThinkingLevel": default,
            }))
            .collect::<Vec<_>>();
        let input: ConnectClientApplyInput = serde_json::from_value(serde_json::json!({
            "tool": "omp",
            "host": "http://127.0.0.1:7331",
            "apiKey": "synthetic-only",
            "models": models,
        }))
        .expect("valid input");
        let temporary = tempfile::tempdir().expect("temporary directory");
        let plan =
            plan_connect_client_apply(&input, &environment(temporary.path()), &BTreeMap::new())
                .expect("OMP plan");
        let document =
            serde_saphyr::from_str::<serde_json::Value>(&planned_text(&plan, "models.yml"))
                .expect("OMP YAML");
        for (model, expected) in document["providers"]["stravia"]["models"]
            .as_array()
            .expect("models")
            .iter()
            .zip(defaults)
        {
            assert_eq!(
                model["thinking"].get("defaultLevel"),
                expected
                    .filter(|level| *level != "off")
                    .map(serde_json::Value::from)
                    .as_ref(),
                "model {}",
                model["id"],
            );
        }
    }

    #[test]
    fn omp_plan_serializes_model_limits_as_yaml_numbers() {
        #[derive(serde::Deserialize)]
        struct Config {
            providers: BTreeMap<String, Provider>,
        }

        #[derive(serde::Deserialize)]
        struct Provider {
            models: Vec<Model>,
        }

        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Model {
            context_window: u64,
            max_tokens: Option<u64>,
        }

        let temporary = tempfile::tempdir().expect("temporary directory");
        let input = standard_input(ConnectClientId::Omp);

        let plan =
            plan_connect_client_apply(&input, &environment(temporary.path()), &BTreeMap::new())
                .expect("OMP plan");
        let text = planned_text(&plan, "models.yml");
        let document =
            serde_saphyr::from_str::<Config>(&text).expect("generated OMP config matches schema");
        let model = &document.providers["stravia"].models[0];

        assert_eq!(model.context_window, 200_000);
        assert_eq!(model.max_tokens, None);
        assert!(!text.contains("$serde_json::private::Number"));
    }

    #[test]
    fn omp_enables_remote_compaction_only_for_eligible_models() {
        let models = |all_capable: bool| {
            serde_json::json!([
                {"modelId": "all-capable", "displayName": "All capable", "supportsRemoteCompaction": all_capable},
                {"modelId": "mixed-targets", "displayName": "Mixed targets", "supportsRemoteCompaction": false},
                {"modelId": "unknown", "displayName": "Unknown"}
            ])
        };
        let apply_input = |all_capable: bool| -> ConnectClientApplyInput {
            serde_json::from_value(serde_json::json!({
                "tool": "omp", "host": "http://127.0.0.1:5174", "apiKey": "test-key",
                "models": models(all_capable),
            }))
            .expect("valid client input")
        };
        let temporary = tempfile::tempdir().expect("temporary directory");
        let plan = plan_connect_client_apply(
            &apply_input(true),
            &environment(temporary.path()),
            &BTreeMap::new(),
        )
        .expect("OMP plan");
        let document: serde_json::Value =
            serde_saphyr::from_str(&planned_text(&plan, "models.yml")).expect("OMP YAML");
        let provider = &document["providers"]["stravia"];
        assert!(
            provider.get("remoteCompaction").is_none(),
            "provider defaults must not enable ineligible models"
        );
        assert_eq!(
            provider["models"][0]["remoteCompaction"],
            serde_json::json!({"enabled": true, "v2StreamingEnabled": true})
        );
        assert!(provider["models"][1].get("remoteCompaction").is_none());
        assert!(provider["models"][2].get("remoteCompaction").is_none());

        let all_capable: ConnectClientApplyInput = serde_json::from_value(serde_json::json!({
            "tool": "omp", "host": "http://127.0.0.1:5174", "apiKey": "test-key",
            "models": [
                {"modelId": "capable-a", "displayName": "Capable A", "supportsRemoteCompaction": true},
                {"modelId": "capable-b", "displayName": "Capable B", "supportsRemoteCompaction": true}
            ]
        }))
        .expect("all-capable client input");
        let all_capable_plan = plan_connect_client_apply(
            &all_capable,
            &environment(temporary.path()),
            &BTreeMap::new(),
        )
        .expect("all-capable OMP plan");
        let all_capable_yaml = planned_text(&all_capable_plan, "models.yml");
        let all_capable_document: serde_json::Value =
            serde_saphyr::from_str(&all_capable_yaml).expect("all-capable OMP YAML");
        let all_capable_provider = &all_capable_document["providers"]["stravia"];
        assert!(all_capable_provider.get("remoteCompaction").is_none());
        let all_capable_models = all_capable_provider["models"].as_array().expect("models");
        assert!(all_capable_models.iter().all(|model| {
            model["remoteCompaction"]
                == serde_json::json!({ "enabled": true, "v2StreamingEnabled": true })
        }));
        assert!(
            preview_connect_client_apply(&all_capable)
                .expect("all-capable OMP preview")
                .preview
                .contains("v2StreamingEnabled")
        );

        // 没有合格模型时，整个生成结果不出现客户端压缩开关。
        let no_capability = plan_connect_client_apply(
            &apply_input(false),
            &environment(temporary.path()),
            &BTreeMap::new(),
        )
        .expect("OMP plan without eligible models");
        let no_capability_yaml = planned_text(&no_capability, "models.yml");
        assert!(!no_capability_yaml.contains("remoteCompaction"));
        assert!(
            !preview_connect_client_apply(&apply_input(false))
                .expect("OMP preview without eligible models")
                .preview
                .contains("remoteCompaction")
        );

        // 服务端 preview 与桌面写入共用同一份规划，不能生成另一套模型开关。
        let preview = preview_connect_client_apply(&apply_input(true)).expect("OMP preview");
        let (_, preview_yaml) = preview
            .preview
            .split_once('\n')
            .expect("config path header");
        let preview_document: serde_json::Value =
            serde_saphyr::from_str(preview_yaml).expect("OMP preview YAML");
        assert_eq!(
            preview_document["providers"]["stravia"]["models"],
            provider["models"]
        );
        assert!(
            preview_document["providers"]["stravia"]
                .get("remoteCompaction")
                .is_none()
        );
    }

    /// OMP 对自定义 Responses 模型默认不发 `strict`，而 Responses 上游省略时会自动严格化；
    /// 配置必须显式声明支持。远程压缩只写在明确支持该能力的合格模型上；Stravia 只支持
    /// V2 流式压缩，因此合格模型显式开启 `v2StreamingEnabled`。OMP 专用字段不写入 Pi。
    #[test]
    fn omp_declares_strict_tool_support_and_model_v2_compaction_but_pi_does_not() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let mut environment = environment(temporary.path());
        environment.insert(
            "PI_CODING_AGENT_DIR".to_owned(),
            temporary.path().join("pi").display().to_string(),
        );
        let mut input = standard_input(ConnectClientId::Omp);
        input.models[0].model_id = "all-capable".to_owned();
        input.models[0].supports_remote_compaction = true;
        input.models[1].model_id = "ineligible".to_owned();

        let omp =
            plan_connect_client_apply(&input, &environment, &BTreeMap::new()).expect("OMP plan");
        let document =
            serde_saphyr::from_str::<serde_json::Value>(&planned_text(&omp, "models.yml"))
                .expect("OMP YAML");
        let provider = &document["providers"]["stravia"];
        assert_eq!(
            provider["compat"]["supportsStrictMode"],
            serde_json::json!(true)
        );
        assert_eq!(
            provider["compat"]["statefulResponses"],
            serde_json::json!(true)
        );
        assert!(provider.get("remoteCompaction").is_none());
        let models = provider["models"].as_array().expect("models");
        assert_eq!(models[0]["id"], "all-capable");
        assert_eq!(models[0]["preferWebsockets"], serde_json::json!(true));
        // 整对象比较锁住只生成 V2 开关，避免 V1 入口配置死灰复燃。
        assert_eq!(
            models[0]["remoteCompaction"],
            serde_json::json!({ "enabled": true, "v2StreamingEnabled": true })
        );
        assert_eq!(models[1]["id"], "ineligible");
        assert_eq!(models[1]["preferWebsockets"], serde_json::json!(true));
        assert!(models[1].get("remoteCompaction").is_none());

        let mut pi_input = standard_input(ConnectClientId::Pi);
        pi_input.models = input.models;
        let pi =
            plan_connect_client_apply(&pi_input, &environment, &BTreeMap::new()).expect("Pi plan");
        let document = serde_json::from_str::<serde_json::Value>(&planned_text(&pi, "models.json"))
            .expect("Pi JSON");
        let provider = &document["providers"]["stravia"];
        assert!(provider.get("compat").is_none());
        assert!(provider.get("remoteCompaction").is_none());
        assert!(
            provider["models"]
                .as_array()
                .expect("models")
                .iter()
                .all(|model| model.get("remoteCompaction").is_none()
                    && model.get("preferWebsockets").is_none())
        );
    }

    /// OMP 的 `providers.<Stravia>` 由接入流程整体拥有：重新接入时，用户已有的 provider 级
    /// `compat` / `remoteCompaction` 和模型级旧压缩配置与其它同层键一样被生成结果替换，
    /// 避免旧的 `enabled: false` 或 V1 配置继续生效；provider 之外的键必须原样保留。
    #[test]
    fn omp_reconnect_replaces_stale_provider_and_model_compaction_keys() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary
            .path()
            .join(".omp")
            .join("agent")
            .join("models.yml");
        let existing = BTreeMap::from([(
            path,
            br#"providers:
  stravia:
    compat:
      supportsStrictMode: false
    remoteCompaction:
      enabled: false
      compactEndpoint: /v1/responses/compact
    models:
      - id: route-one
        remoteCompaction:
          enabled: true
          compactEndpoint: /v1/responses/compact
      - id: route-two
        remoteCompaction:
          enabled: true
          v2StreamingEnabled: true
  other:
    name: Other
modelRoles:
  default: other/current
"#
            .to_vec(),
        )]);
        let mut input = standard_input(ConnectClientId::Omp);
        input.models[0].supports_remote_compaction = true;

        let plan = plan_connect_client_apply(&input, &environment(temporary.path()), &existing)
            .expect("OMP plan");
        let document =
            serde_saphyr::from_str::<serde_json::Value>(&planned_text(&plan, "models.yml"))
                .expect("OMP YAML");
        assert_eq!(document["modelRoles"]["default"], "other/current");
        assert_eq!(document["providers"]["other"]["name"], "Other");
        let provider = &document["providers"]["stravia"];
        assert_eq!(
            provider["compat"],
            serde_json::json!({
                "supportsStrictMode": true,
                "statefulResponses": true,
            })
        );
        assert!(provider.get("remoteCompaction").is_none());
        let models = provider["models"].as_array().expect("models");
        assert_eq!(models[0]["id"], "route-one");
        assert_eq!(
            models[0]["remoteCompaction"],
            serde_json::json!({ "enabled": true, "v2StreamingEnabled": true })
        );
        assert_eq!(models[1]["id"], "route-two");
        assert!(models[1].get("remoteCompaction").is_none());
    }

    /// OMP 默认只保留最近 5 张图片，超出时改写已发送历史并使上游缓存失效；预算只写给
    /// 接受图片输入的模型，且只写在 OMP 自己的 provider 上。
    #[test]
    fn omp_raises_image_count_budget_only_for_image_models_and_not_for_pi() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let mut environment = environment(temporary.path());
        environment.insert(
            "PI_CODING_AGENT_DIR".to_owned(),
            temporary.path().join("pi").display().to_string(),
        );
        let configure = |tool| {
            let mut input = standard_input(tool);
            let mut text_only = model("text-only", "Text only");
            text_only.supports_image_input = false;
            input.models = vec![model("vision", "Vision"), text_only];
            input
        };

        let omp = plan_connect_client_apply(
            &configure(ConnectClientId::Omp),
            &environment,
            &BTreeMap::new(),
        )
        .expect("OMP plan");
        let document =
            serde_saphyr::from_str::<serde_json::Value>(&planned_text(&omp, "models.yml"))
                .expect("OMP YAML");
        let models = &document["providers"]["stravia"]["models"];
        assert_eq!(models[0]["imageCountBudget"], serde_json::json!(20));
        assert!(models[1].get("imageCountBudget").is_none());

        // 透明图片理解让文本模型也接受图片输入，预算随之写入。
        let mut transparent = configure(ConnectClientId::Omp);
        transparent.transparent_image_input_enabled = true;
        let omp = plan_connect_client_apply(&transparent, &environment, &BTreeMap::new())
            .expect("OMP plan");
        let document =
            serde_saphyr::from_str::<serde_json::Value>(&planned_text(&omp, "models.yml"))
                .expect("OMP YAML");
        assert_eq!(
            document["providers"]["stravia"]["models"][1]["imageCountBudget"],
            serde_json::json!(20)
        );

        let pi = plan_connect_client_apply(
            &configure(ConnectClientId::Pi),
            &environment,
            &BTreeMap::new(),
        )
        .expect("Pi plan");
        let document = serde_json::from_str::<serde_json::Value>(&planned_text(&pi, "models.json"))
            .expect("Pi JSON");
        assert!(
            document["providers"]["stravia"]["models"]
                .as_array()
                .expect("models")
                .iter()
                .all(|model| model.get("imageCountBudget").is_none())
        );
    }

    #[test]
    fn omp_preview_does_not_require_a_server_home_directory() {
        let input = standard_input(ConnectClientId::Omp);
        let plan = preview_connect_client_apply(&input)
            .expect("server preview must not resolve a local home directory");
        assert_eq!(plan.paths, ["~/.omp/agent/models.yml"]);
        let document: serde_json::Value = serde_saphyr::from_str(&plan.preview).expect("OMP YAML");
        assert_eq!(
            document["providers"]["stravia"]["models"][0]["id"],
            "route-one"
        );
        assert!(plan.files.is_empty());
        let error = plan_connect_client_apply(&input, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("Desktop writes still require a real home directory");
        assert_eq!(error.code, "global_path_unavailable");
    }
}
