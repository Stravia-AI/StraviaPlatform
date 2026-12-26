use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{ConfigPaths, configured_root, error, json_plan, parse_json};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

const CUSTOM_HEADERS_ENV: &str = "ANTHROPIC_CUSTOM_HEADERS";
const SKIP_INJECTION_HEADER: &str = "X-Stravia-Skip-Injection";
const DEFAULT_SKIP_INJECTION_LINE: &str = "X-Stravia-Skip-Injection: web_search.query";

// CLAUDE_CODE_MAX_OUTPUT_TOKENS 是进程级配置，不能用于逐模型上限。
pub(super) fn plan(
    input: &ConnectClientApplyInput,
    paths: &ConfigPaths<'_>,
    existing_files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let [path] = paths.resolve(["~/.claude/settings.json"], |environment| {
        Ok([configured_root(environment, "CLAUDE_CONFIG_DIR", ".claude")?.join("settings.json")])
    })?;
    let mappings = input.mappings.as_ref().ok_or_else(|| {
        error(
            "invalid_input",
            "Claude Code requires all four model mappings",
            None,
        )
    })?;
    let allowed_models = input
        .models
        .iter()
        .map(|model| model.model_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if [
        &mappings.default_model,
        &mappings.haiku_model,
        &mappings.sonnet_model,
        &mappings.opus_model,
    ]
    .iter()
    .any(|model| !allowed_models.contains(model.as_str()))
    {
        return Err(error(
            "invalid_input",
            "Claude Code model mappings must use models authorized for the API Key",
            None,
        ));
    }

    let owned_environment = JsonMap::from_iter([
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), json!(input.api_key)),
        (
            "ANTHROPIC_BASE_URL".to_owned(),
            json!(input.host.trim_end_matches('/')),
        ),
        ("ANTHROPIC_MODEL".to_owned(), json!(mappings.default_model)),
        (
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".to_owned(),
            json!(mappings.haiku_model),
        ),
        (
            "ANTHROPIC_DEFAULT_SONNET_MODEL".to_owned(),
            json!(mappings.sonnet_model),
        ),
        (
            "ANTHROPIC_DEFAULT_OPUS_MODEL".to_owned(),
            json!(mappings.opus_model),
        ),
    ]);
    let mut document = parse_json(&path, existing_files.get(&path), false)?;
    let root_object = document.as_object_mut().ok_or_else(|| {
        error(
            "merge_error",
            "Claude Code settings must contain a JSON object",
            Some(&path),
        )
    })?;
    let environment_value = root_object
        .entry("env")
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    let environment_object = environment_value.as_object_mut().ok_or_else(|| {
        error(
            "merge_error",
            "Claude Code `env` must contain a JSON object",
            Some(&path),
        )
    })?;
    let custom_headers = merge_custom_headers(environment_object.get(CUSTOM_HEADERS_ENV), &path)?;
    environment_object.extend(owned_environment.clone());
    environment_object.insert(CUSTOM_HEADERS_ENV.to_owned(), json!(custom_headers));

    let mut preview_environment = owned_environment;
    preview_environment.insert(
        CUSTOM_HEADERS_ENV.to_owned(),
        json!(DEFAULT_SKIP_INJECTION_LINE),
    );
    json_plan(
        path,
        document,
        JsonValue::Object(JsonMap::from_iter([(
            "env".to_owned(),
            JsonValue::Object(preview_environment),
        )])),
    )
}

fn merge_custom_headers(
    existing: Option<&JsonValue>,
    path: &std::path::Path,
) -> Result<String, ConnectClientApplyError> {
    let Some(existing) = existing else {
        return Ok(DEFAULT_SKIP_INJECTION_LINE.to_owned());
    };
    let existing = existing.as_str().ok_or_else(|| {
        error(
            "merge_error",
            "Claude Code `env.ANTHROPIC_CUSTOM_HEADERS` must be a string",
            Some(path),
        )
    })?;
    if existing.trim().is_empty() {
        return Ok(DEFAULT_SKIP_INJECTION_LINE.to_owned());
    }
    let has_skip = existing.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(SKIP_INJECTION_HEADER))
    });
    if has_skip {
        return Ok(existing.to_owned());
    }
    if existing.ends_with('\n') {
        Ok(format!("{existing}{DEFAULT_SKIP_INJECTION_LINE}"))
    } else {
        Ok(format!("{existing}\n{DEFAULT_SKIP_INJECTION_LINE}"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::connect_client_apply::tests::{environment, model};
    use crate::connect_client_apply::{
        ClaudeModelMappings, ConnectClientApplyInput, ConnectClientId, plan_connect_client_apply,
    };

    #[test]
    fn claude_plan_merges_only_anthropic_environment_mappings() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let claude_home = temporary.path().join("claude-global");
        let mut environment = environment(temporary.path());
        environment.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            claude_home.display().to_string(),
        );
        let settings_path = claude_home.join("settings.json");
        let existing = BTreeMap::from([(
            settings_path.clone(),
            br#"{
  "env": { "KEEP_ME": "yes", "ANTHROPIC_MODEL": "old" },
  "permissions": { "allow": ["Bash(git status)"] },
  "effortLevel": "low",
  "autoCompactWindow": 64000
}"#
            .to_vec(),
        )]);
        let input = ConnectClientApplyInput {
            tool: ConnectClientId::ClaudeCode,
            host: "http://127.0.0.1:6188".to_owned(),
            api_key: "sk-claude".to_owned(),
            models: vec![
                model("route-default", "Default"),
                model("route-haiku", "Haiku"),
                model("route-sonnet", "Sonnet"),
                model("route-opus", "Opus"),
            ],
            transparent_image_input_enabled: false,
            omp: None,
            mappings: Some(ClaudeModelMappings {
                default_model: "route-default".to_owned(),
                haiku_model: "route-haiku".to_owned(),
                sonnet_model: "route-sonnet".to_owned(),
                opus_model: "route-opus".to_owned(),
            }),
        };

        let plan = plan_connect_client_apply(&input, &environment, &existing).expect("valid plan");

        assert_eq!(plan.paths, vec![settings_path.display().to_string()]);
        let settings: serde_json::Value =
            serde_json::from_slice(&plan.files[0].bytes).expect("valid JSON");
        assert_eq!(settings["env"]["KEEP_ME"], "yes");
        assert_eq!(settings["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-claude");
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:6188"
        );
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "route-default");
        assert_eq!(
            settings["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
            "route-haiku"
        );
        assert_eq!(
            settings["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "route-sonnet"
        );
        assert_eq!(
            settings["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
            "route-opus"
        );
        assert_eq!(
            settings["env"]["ANTHROPIC_CUSTOM_HEADERS"],
            "X-Stravia-Skip-Injection: web_search.query"
        );
        assert_eq!(settings["permissions"]["allow"][0], "Bash(git status)");
        assert_eq!(settings["effortLevel"], "low");
        assert_eq!(settings["autoCompactWindow"], 64_000);
        assert!(
            plan.preview
                .contains("\"ANTHROPIC_MODEL\": \"route-default\"")
        );
        assert!(plan.preview.contains(
            "\"ANTHROPIC_CUSTOM_HEADERS\": \"X-Stravia-Skip-Injection: web_search.query\""
        ));
        assert!(!plan.preview.contains("effortLevel"));
        assert!(!plan.preview.contains("autoCompactWindow"));
        assert!(!plan.preview.contains("KEEP_ME"));
    }

    #[test]
    fn claude_plan_seeds_default_skip_injection_and_respects_existing_headers() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let environment = environment(temporary.path());
        let settings_path = temporary.path().join(".claude").join("settings.json");
        let input = ConnectClientApplyInput {
            tool: ConnectClientId::ClaudeCode,
            host: "http://127.0.0.1:6188".to_owned(),
            api_key: "sk-claude".to_owned(),
            models: vec![
                model("route-default", "Default"),
                model("route-haiku", "Haiku"),
                model("route-sonnet", "Sonnet"),
                model("route-opus", "Opus"),
            ],
            transparent_image_input_enabled: false,
            omp: None,
            mappings: Some(ClaudeModelMappings {
                default_model: "route-default".to_owned(),
                haiku_model: "route-haiku".to_owned(),
                sonnet_model: "route-sonnet".to_owned(),
                opus_model: "route-opus".to_owned(),
            }),
        };

        // 已有其他自定义头时追加一行，且不把用户私有头泄露到预览中。
        for (existing_headers, expected) in [
            (
                "X-Team: dev\nX-Trace: custom",
                "X-Team: dev\nX-Trace: custom\nX-Stravia-Skip-Injection: web_search.query",
            ),
            (
                "X-Team: dev\n",
                "X-Team: dev\nX-Stravia-Skip-Injection: web_search.query",
            ),
            ("  \n\t ", "X-Stravia-Skip-Injection: web_search.query"),
            (
                "X-Team: dev\r\nx-stravia-skip-injection: history_recall",
                "X-Team: dev\r\nx-stravia-skip-injection: history_recall",
            ),
        ] {
            let existing = BTreeMap::from([(
                settings_path.clone(),
                serde_json::to_vec(&serde_json::json!({
                    "env": { "ANTHROPIC_CUSTOM_HEADERS": existing_headers }
                }))
                .unwrap(),
            )]);
            let plan =
                plan_connect_client_apply(&input, &environment, &existing).expect("valid plan");
            let settings: serde_json::Value =
                serde_json::from_slice(&plan.files[0].bytes).expect("valid JSON");
            assert_eq!(settings["env"]["ANTHROPIC_CUSTOM_HEADERS"], expected);
            assert!(!plan.preview.contains("X-Team"));
            assert!(!plan.preview.contains("X-Trace"));
            assert!(!plan.preview.contains("history_recall"));
            assert!(plan.preview.contains(
                "\"ANTHROPIC_CUSTOM_HEADERS\": \"X-Stravia-Skip-Injection: web_search.query\""
            ));
        }

        // 非字符串类型必须返回结构化 merge_error。
        for invalid in [
            serde_json::json!(123),
            serde_json::json!(["X-Team: dev"]),
            serde_json::Value::Null,
        ] {
            let existing = BTreeMap::from([(
                settings_path.clone(),
                serde_json::to_vec(&serde_json::json!({
                    "env": { "ANTHROPIC_CUSTOM_HEADERS": invalid }
                }))
                .unwrap(),
            )]);
            let error = plan_connect_client_apply(&input, &environment, &existing)
                .expect_err("non-string ANTHROPIC_CUSTOM_HEADERS must fail with merge_error");
            assert_eq!(error.code, "merge_error");
            assert_eq!(error.path, Some(settings_path.display().to_string()));
        }
    }
}
