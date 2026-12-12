use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::support::{ConfigPaths, configured_root, error, json_plan, parse_json};
use super::{ConnectClientApplyError, ConnectClientApplyInput, ConnectClientApplyPlan};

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
    environment_object.extend(owned_environment.clone());

    json_plan(
        path,
        document,
        JsonValue::Object(JsonMap::from_iter([(
            "env".to_owned(),
            JsonValue::Object(owned_environment),
        )])),
    )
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
        assert_eq!(settings["permissions"]["allow"][0], "Bash(git status)");
        assert_eq!(settings["effortLevel"], "low");
        assert_eq!(settings["autoCompactWindow"], 64_000);
        assert!(
            plan.preview
                .contains("\"ANTHROPIC_MODEL\": \"route-default\"")
        );
        assert!(!plan.preview.contains("effortLevel"));
        assert!(!plan.preview.contains("autoCompactWindow"));
        assert!(!plan.preview.contains("KEEP_ME"));
    }
}
