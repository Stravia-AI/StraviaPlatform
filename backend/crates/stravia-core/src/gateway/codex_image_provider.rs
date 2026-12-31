use crate::Gateway;
use crate::db::models::{CreateProviderRecord, UpsertOAuthCredential};
use serde_json::json;

pub(crate) async fn create_image_provider(gateway: &Gateway, base_url: String) -> String {
    crate::plugin::test_support::install_distributed_vendor(gateway, "openai-codex")
        .await
        .expect("Codex vendor plugin");
    let generation_provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Local Codex image fixture".into(),
            vendor: Some("openai-codex".into()),
            protocol: "open-responses".into(),
            base_url: base_url.clone(),
            preset_key: Some("openai".into()),
            channel: Some("codex".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("local Codex Provider");
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &generation_provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "local-test-not-a-production-credential".into(),
                resource_url: Some(base_url),
                ..Default::default()
            },
        )
        .await
        .expect("local Codex credential");
    gateway
        .admin()
        .create_manual_provider_model(
            &generation_provider.id,
            "gpt-5.4",
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": "gpt-5.4",
                    "name": "Local GPT",
                    "attachment": true,
                    "tool_call": true,
                    "capabilities": ["media_image"],
                    "modalities": {"input": ["text", "image"], "output": ["text", "image"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("local Codex model");
    generation_provider.id
}
