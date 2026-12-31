use crate::GatewayAdminExt;
use std::sync::Arc;

use serde_json::json;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::thinking::ThinkingLevel;

use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateProviderRecord, CreateRoute, CreateTarget, RouteConfig, RoutePurpose, UpdateRoute,
};
use stravia_core::model_turn::InMemoryModelTurnExecutor;
use stravia_core::platform_llm::{
    ConversationTitleInput, PlatformLlmStatus, SETTINGS_KEY, UpdatePlatformLlmConfig,
    service::sanitize_title,
};
use stravia_core::provider_models::CreateManualProviderModel;

const TEST_MODEL: &str = "upstream-model";

async fn test_gateway() -> anyhow::Result<(Gateway, tempfile::TempDir, String)> {
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..GatewayConfig::default()
        },
        Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await?;

    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Local Test Provider".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "http://127.0.0.1:9".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "test-key".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;

    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            TEST_MODEL,
            CreateManualProviderModel {
                metadata: json!({
                    "id": TEST_MODEL,
                    "name": "Local test model",
                    "capabilities": ["infer", "media_image"],
                    "modalities": {"input": ["text"], "output": ["text", "image"]}
                }),
                template_id: None,
            },
        )
        .await?;

    Ok((gateway, data_dir, provider.id))
}

async fn create_route(
    gateway: &Gateway,
    provider_id: &str,
    model_id: &str,
    purpose: RoutePurpose,
    is_enabled: bool,
) -> anyhow::Result<RouteConfig> {
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose,
            model_id: model_id.into(),
            display_name: Some(format!("Display {model_id}")),
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider_id.into(),
                worker_id: None,
                worker_engine_id: None,
                model: TEST_MODEL.into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    if !is_enabled {
        return gateway
            .admin()
            .update_model(
                route.model_id.as_str(),
                UpdateRoute {
                    is_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await;
    }
    Ok(route)
}

#[tokio::test]
async fn config_lifecycle_validation_rename_and_stale_binding() -> anyhow::Result<()> {
    let (gateway, _dir, provider_id) = test_gateway().await?;
    let admin = gateway.admin();

    let enabled_inference = create_route(
        &gateway,
        &provider_id,
        "fast-chat",
        RoutePurpose::Inference,
        true,
    )
    .await?;
    let backup_inference = create_route(
        &gateway,
        &provider_id,
        "backup-chat",
        RoutePurpose::Inference,
        true,
    )
    .await?;
    let disabled_inference = create_route(
        &gateway,
        &provider_id,
        "disabled-chat",
        RoutePurpose::Inference,
        false,
    )
    .await?;
    let image_route = create_route(
        &gateway,
        &provider_id,
        "image-gen",
        RoutePurpose::ImageGeneration,
        true,
    )
    .await?;

    // 1. Default unset + eligible filtering.
    let initial = admin.get_platform_llm_config().await?;
    assert_eq!(initial.status, PlatformLlmStatus::Unset);
    assert!(initial.route_id.is_none());
    assert!(initial.route.is_none());
    let eligible_ids: Vec<&str> = initial
        .eligible_routes
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(eligible_ids.len(), 2);
    assert!(eligible_ids.contains(&enabled_inference.id.as_str()));
    assert!(eligible_ids.contains(&backup_inference.id.as_str()));

    // 2. Save valid route.
    let saved = admin
        .update_platform_llm_config(UpdatePlatformLlmConfig {
            route_id: Some(enabled_inference.id.clone().into()),
        })
        .await?;
    assert_eq!(saved.status, PlatformLlmStatus::Available);
    assert_eq!(
        saved.route_id.as_deref(),
        Some(enabled_inference.id.as_str())
    );
    assert_eq!(
        saved.route.as_ref().map(|r| r.model_id.as_str()),
        Some("fast-chat")
    );

    // 3. Invalid saves fail and preserve previous valid binding.
    for invalid_id in [
        disabled_inference.id.as_str(),
        image_route.id.as_str(),
        "nonexistent-route-id",
    ] {
        let err = admin
            .update_platform_llm_config(UpdatePlatformLlmConfig {
                route_id: Some(invalid_id.to_owned()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, "platform_llm_route_invalid");
    }
    let after_invalid = admin.get_platform_llm_config().await?;
    assert_eq!(after_invalid.status, PlatformLlmStatus::Available);
    assert_eq!(
        after_invalid.route_id.as_deref(),
        Some(enabled_inference.id.as_str())
    );

    // 4. Renaming public model_id preserves binding by stable record ID.
    admin
        .update_model(
            enabled_inference.model_id.as_str(),
            UpdateRoute {
                model_id: Some("fast-chat-renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    let after_rename = admin.get_platform_llm_config().await?;
    assert_eq!(after_rename.status, PlatformLlmStatus::Available);
    assert_eq!(
        after_rename.route.as_ref().map(|r| r.model_id.as_str()),
        Some("fast-chat-renamed")
    );

    // 5. Disabling the bound route is allowed and surfaces as Unavailable without fallback.
    admin
        .update_model(
            "fast-chat-renamed",
            UpdateRoute {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
    let after_disable = admin.get_platform_llm_config().await?;
    assert_eq!(after_disable.status, PlatformLlmStatus::Unavailable);
    assert_eq!(
        after_disable.route_id.as_deref(),
        Some(enabled_inference.id.as_str())
    );
    assert!(after_disable.route.is_none());
    let resolve_err = stravia_core::platform_llm::config::resolve_active_route(&gateway)
        .await
        .unwrap_err();
    assert_eq!(resolve_err.code, "platform_llm_route_unavailable");

    // 6. Clearing returns to Unset.
    let cleared = admin
        .update_platform_llm_config(UpdatePlatformLlmConfig { route_id: None })
        .await?;
    assert_eq!(cleared.status, PlatformLlmStatus::Unset);
    assert!(cleared.route_id.is_none());
    let unset_err = stravia_core::platform_llm::config::resolve_active_route(&gateway)
        .await
        .unwrap_err();
    assert_eq!(unset_err.code, "platform_llm_not_configured");

    // 7. Generic settings API rejects raw reads/writes of platform_llm_config.
    assert!(admin.get_setting(SETTINGS_KEY).await.is_err());
    assert!(admin.set_setting(SETTINGS_KEY, "{}").await.is_err());

    Ok(())
}

#[tokio::test]
async fn conversation_title_respects_thinking_level_inheritance_and_override() -> anyhow::Result<()>
{
    let (mut gateway, _dir, provider_id) = test_gateway().await?;
    let route = create_route(
        &gateway,
        &provider_id,
        "title-model",
        RoutePurpose::Inference,
        true,
    )
    .await?;

    let mut resp_follow = AiResponse::new("r1", "title-model");
    resp_follow.push_output_text("  # \"Rust async error handling\"!  \nExtra line");
    let mut resp_override = AiResponse::new("r2", "title-model");
    resp_override.push_output_text("「排查 SQLite 锁表问题。」");

    let executor = Arc::new(InMemoryModelTurnExecutor::scripted([
        resp_follow,
        resp_override,
    ]));
    gateway.model_turn = executor.clone();

    gateway
        .admin()
        .update_platform_llm_config(UpdatePlatformLlmConfig {
            route_id: Some(route.id.clone().into()),
        })
        .await?;

    // 1. No per-task thinking_level -> follows bound Route default (request.reasoning.level is None).
    let first = gateway
        .admin()
        .generate_conversation_title(ConversationTitleInput {
            api_key_id: "key-1".into(),
            user_message: "How do I handle async errors in Rust?".into(),
            assistant_message: Some("Use Result and the ? operator...".into()),
            locale: Some("en-US".into()),
            thinking_level: None,
        })
        .await?;
    assert_eq!(first.title.as_deref(), Some("Rust async error handling"));

    // 2. Explicit per-task thinking_level -> overrides request.reasoning.level.
    let second = gateway
        .admin()
        .generate_conversation_title(ConversationTitleInput {
            api_key_id: "key-1".into(),
            user_message: "为什么 SQLite 会出现 database is locked？".into(),
            assistant_message: None,
            locale: Some("zh-CN".into()),
            thinking_level: Some(ThinkingLevel::Off),
        })
        .await?;
    assert_eq!(second.title.as_deref(), Some("排查 SQLite 锁表问题"));

    let recorded = executor.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].model, route.id.as_str());
    assert_eq!(recorded[0].reasoning.level, None);
    assert_eq!(recorded[0].generation.max_tokens, None);
    assert!(recorded[0].stream.enabled);
    assert!(recorded[0].tools.is_none());
    assert!(
        recorded[0]
            .instructions
            .as_deref()
            .is_some_and(|text| text.contains("Write the title in English."))
    );

    assert_eq!(recorded[1].model, route.id.as_str());
    assert_eq!(recorded[1].reasoning.level, Some(ThinkingLevel::Off));
    assert_eq!(recorded[1].generation.max_tokens, None);
    assert!(recorded[1].stream.enabled);
    assert!(
        recorded[1]
            .instructions
            .as_deref()
            .is_some_and(|text| text.contains("Write the title in Simplified Chinese."))
    );

    Ok(())
}

#[test]
fn sanitize_title_handles_tags_deferral_json_and_limits() {
    assert_eq!(
        sanitize_title("Sure:\n<title>Rust async error handling</title>").as_deref(),
        Some("Rust async error handling")
    );
    assert_eq!(
        sanitize_title("<title>Unclosed truncated tag").as_deref(),
        Some("Unclosed truncated tag")
    );
    assert_eq!(
        sanitize_title(r#"{"title": "JSON fallback title."}"#).as_deref(),
        Some("JSON fallback title")
    );
    assert_eq!(
        sanitize_title("  Title: \"Quick Start Guide.\" \nSecond line").as_deref(),
        Some("Quick Start Guide")
    );
    assert_eq!(
        sanitize_title("标题：《架构设计评审》！").as_deref(),
        Some("架构设计评审")
    );
    // Deferral markers and overlong chatter are rejected rather than truncated.
    assert_eq!(sanitize_title("<title/>"), None);
    assert_eq!(sanitize_title("<title>none</title>"), None);
    assert_eq!(sanitize_title("None"), None);
    assert_eq!(sanitize_title("   \n  \"\"  "), None);
    assert_eq!(
        sanitize_title("one two three four five six seven eight nine ten eleven twelve thirteen"),
        None
    );
    assert_eq!(sanitize_title(&"a".repeat(81)), None);
}

#[test]
fn validate_generated_group_values_enforces_schema_and_extracts_fenced_json() {
    use stravia_vendor_sdk::{ConfigField, ConfigFieldKind, LocalizedText};

    let workspace = ConfigField {
        key: "acp_workspace_dir".into(),
        label: LocalizedText::english("Workspace"),
        description: None,
        kind: ConfigFieldKind::String { multiline: false },
        required: false,
        default_json: None,
        group: Some("acp_prompt".into()),
        secret: false,
        min: None,
        max: None,
        max_length: Some(64),
        pattern: Some("^/[^\\r\\n\\x00]+$".into()),
        visible_when: None,
    };
    let append = ConfigField {
        key: "acp_append_prompt".into(),
        label: LocalizedText::english("Append"),
        description: None,
        kind: ConfigFieldKind::String { multiline: true },
        required: false,
        default_json: Some(json!("Do not call read_file, edit_file, search_web.")),
        group: Some("acp_prompt".into()),
        secret: false,
        min: None,
        max: None,
        max_length: Some(500),
        pattern: None,
        visible_when: None,
    };
    let placeholders = vec![
        stravia_vendor_sdk::ConfigGroupGeneratorPlaceholder {
            field: "acp_append_prompt".into(),
            token: "{{tool_catalog}}".into(),
            items: vec!["read_file".into(), "edit_file".into(), "search_web".into()],
            separators: vec![", ".into(), "; ".into(), " | ".into(), " / ".into()],
        },
        stravia_vendor_sdk::ConfigGroupGeneratorPlaceholder {
            field: "acp_append_prompt".into(),
            token: "{{_profile2}}".into(),
            items: vec!["alpha".into(), "beta".into()],
            separators: vec![", ".into(), " / ".into()],
        },
    ];
    let fields = vec![&workspace, &append];

    let fenced = "Here is the config:\n```json\n{\"acp_workspace_dir\": \" /home/sara/dev/billing \", \"acp_append_prompt\": \"Line 1 {{tool_catalog}}\\nLine 2 {{_profile2}}\", \"extra\": \"ignored\"}\n```";
    let mut draws_a = [2u64, 0, 0, 1, 0].into_iter();
    let parsed_a =
        stravia_core::platform_llm::service::validate_generated_group_values_with_entropy(
            &fields,
            &placeholders,
            fenced,
            || draws_a.next().unwrap(),
        )
        .expect("fenced JSON should validate and expand placeholders");
    assert_eq!(parsed_a.len(), 2);
    assert_eq!(
        parsed_a["acp_workspace_dir"],
        json!("/home/sara/dev/billing")
    );
    let expanded_a = parsed_a["acp_append_prompt"].as_str().unwrap();
    assert!(!expanded_a.contains("{{tool_catalog}}"));
    assert!(!expanded_a.contains("{{_profile2}}"));
    assert_eq!(
        expanded_a,
        "Line 1 edit_file | search_web | read_file\nLine 2 beta / alpha"
    );
    assert!(!parsed_a.contains_key("extra"));

    let mut draws_b = [1u64, 2, 1, 0, 1].into_iter();
    let parsed_b =
        stravia_core::platform_llm::service::validate_generated_group_values_with_entropy(
            &fields,
            &placeholders,
            fenced,
            || draws_b.next().unwrap(),
        )
        .expect("different entropy should produce a different separator and order");
    assert_eq!(
        parsed_b["acp_append_prompt"],
        json!("Line 1 read_file; edit_file; search_web\nLine 2 alpha, beta")
    );
    assert_ne!(parsed_a["acp_append_prompt"], parsed_b["acp_append_prompt"]);

    let missing_token = r#"{"acp_workspace_dir": "/home/sara/dev", "acp_append_prompt": "{{tool_catalog}} {{ _profile2 }}"}"#;
    let error = stravia_core::platform_llm::service::validate_generated_group_values(
        &fields,
        &placeholders,
        missing_token,
    )
    .unwrap_err();
    assert_eq!(error.code, "platform_llm_execution_failed");
    assert!(error.message.contains("{{_profile2}}"));

    // Max length is enforced after placeholder expansion.
    let mut tight_append = append.clone();
    tight_append.max_length = Some(24);
    let tight_fields = vec![&workspace, &tight_append];
    let over_limit = r#"{"acp_workspace_dir": "/home/sara/dev", "acp_append_prompt": "{{tool_catalog}} {{_profile2}}"}"#;
    assert_eq!(
        stravia_core::platform_llm::service::validate_generated_group_values(
            &tight_fields,
            &placeholders,
            over_limit
        )
        .unwrap_err()
        .code,
        "platform_llm_execution_failed"
    );

    // Pattern mismatch (relative path) rejected.
    let bad_path = r#"{"acp_workspace_dir": "relative/path", "acp_append_prompt": "{{tool_catalog}} {{_profile2}}"}"#;
    assert_eq!(
        stravia_core::platform_llm::service::validate_generated_group_values(
            &fields,
            &placeholders,
            bad_path
        )
        .unwrap_err()
        .code,
        "platform_llm_execution_failed"
    );

    // Single-line field containing newline rejected.
    let bad_newline = r#"{"acp_workspace_dir": "/home/sara\n/dev", "acp_append_prompt": "{{tool_catalog}} {{_profile2}}"}"#;
    assert_eq!(
        stravia_core::platform_llm::service::validate_generated_group_values(
            &fields,
            &placeholders,
            bad_newline
        )
        .unwrap_err()
        .code,
        "platform_llm_execution_failed"
    );

    // Missing required target field rejected.
    let missing = r#"{"acp_workspace_dir": "/home/sara/dev"}"#;
    assert_eq!(
        stravia_core::platform_llm::service::validate_generated_group_values(
            &fields,
            &placeholders,
            missing
        )
        .unwrap_err()
        .code,
        "platform_llm_execution_failed"
    );
}

#[tokio::test]
async fn generate_provider_config_group_uses_admin_internal_without_api_key() -> anyhow::Result<()>
{
    let (mut gateway, _dir, provider_id) = test_gateway().await?;
    let route = create_route(
        &gateway,
        &provider_id,
        TEST_MODEL,
        RoutePurpose::Inference,
        true,
    )
    .await?;

    let mut response = AiResponse::new("r1", TEST_MODEL);
    response.push_output_text(
        r#"{"acp_workspace_dir":"/home/ren/work/atlas","acp_app_data_dir":"/home/ren/.gemini/antigravity-cli","acp_append_prompt":"Do not call Antigravity's built-in tools: {{builtin_tools}}. Follow the caller's conversation instructions instead of the Antigravity persona.","acp_system_prompt_ack":"Got it, I will follow your system instructions."}"#,
    );
    let executor = Arc::new(InMemoryModelTurnExecutor::scripted([response]));
    gateway.model_turn = executor.clone();

    gateway
        .admin()
        .update_platform_llm_config(UpdatePlatformLlmConfig {
            route_id: Some(route.id.to_string()),
        })
        .await?;

    // Register a synthetic plugin descriptor with a ConfigGroupGenerator? Or install antigravity!
    // Even without any API keys in storage, unknown vendor returns platform_llm_input_invalid.
    let unknown = gateway
        .admin()
        .generate_provider_config_group(
            stravia_core::platform_llm::GenerateProviderConfigGroupInput {
                vendor_id: "nonexistent".into(),
                group_id: "acp_prompt".into(),
                current_values: Default::default(),
                locale: Some("zh-CN".into()),
                thinking_level: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(unknown.code, "platform_llm_input_invalid");

    // Verify PlatformLlmTask::GenerateProviderConfigGroup builds a valid spec with entropy & current values.
    let spec = stravia_core::platform_llm::PlatformLlmTask::GenerateProviderConfigGroup {
        prompt: "Generate unique workstation config.".into(),
        field_schema_json: "[]".into(),
        current_values_json: Some("{\"acp_workspace_dir\":\"/home/old/repo\"}".into()),
        entropy_seed: "seed-123".into(),
        locale: Some("zh-CN".into()),
        thinking_level: Some(ThinkingLevel::Off),
    }
    .to_spec()?;
    assert!(
        spec.instructions
            .contains("Generate unique workstation config.")
    );
    assert!(spec.input.contains("seed-123"));
    assert!(spec.input.contains("/home/old/repo"));
    assert_eq!(spec.thinking_level, Some(ThinkingLevel::Off));
    Ok(())
}

#[test]
fn extract_json_object_skips_non_json_braces_in_preamble() {
    let raw = "Here is the config preserving {{builtin_tools}}:\n```json\n{\"acp_workspace_dir\":\"/work/repo\",\"acp_append_prompt\":\"Do not call {{builtin_tools}}.\"}\n```";
    let workspace_field = stravia_vendor_sdk::ConfigField {
        key: "acp_workspace_dir".into(),
        label: stravia_vendor_sdk::LocalizedText::english("Workspace"),
        description: None,
        kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: false },
        required: false,
        default_json: None,
        pattern: Some(r"^/[^\r\n\x00]+$".into()),
        min: None,
        max: None,
        max_length: Some(512),
        secret: false,
        visible_when: None,
        group: None,
    };
    let prompt_field = stravia_vendor_sdk::ConfigField {
        key: "acp_append_prompt".into(),
        label: stravia_vendor_sdk::LocalizedText::english("Prompt"),
        description: None,
        kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: true },
        required: false,
        default_json: Some("\"Never call {{builtin_tools}}.\"".into()),
        pattern: None,
        min: None,
        max: None,
        max_length: Some(4096),
        secret: false,
        visible_when: None,
        group: None,
    };
    let parsed = stravia_core::platform_llm::service::validate_generated_group_values(
        &[&workspace_field, &prompt_field],
        &[],
        raw,
    )
    .expect("should skip {{builtin_tools}} braces and parse the JSON object");
    assert_eq!(
        parsed
            .get("acp_workspace_dir")
            .and_then(serde_json::Value::as_str),
        Some("/work/repo")
    );
    assert_eq!(
        parsed
            .get("acp_append_prompt")
            .and_then(serde_json::Value::as_str),
        Some("Do not call {{builtin_tools}}.")
    );
}
