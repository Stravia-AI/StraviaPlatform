use super::*;
use stravia_admin::GatewayAdminExt;
use uuid::Uuid;

use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

const FAR_FUTURE_RFC3339: &str = "2099-01-01T00:00:00Z";
const CODEX_RUNTIME_URL: &str = "https://chatgpt.com/backend-api/codex";
#[tokio::test]
async fn copying_targets_does_not_replace_oauth_binding() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let original = gw
        .storage
        .providers()
        .create(oauth_provider_record())
        .await?;
    seed_oauth_credential(&gw, &original.id, "original-access", "original-refresh").await?;
    let input = CreateProvider {
        name: Some("Rejected copy".into()),
        source: ProviderSourceInput::Custom {
            vendor: "openai-codex".into(),
            protocol: Some(original.protocol.clone()),
            channel: "codex".into(),
            base_url: original.base_url.clone(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: Default::default(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    };
    let err = gw
        .admin()
        .connect_provider_copy(&original.id, Uuid::new_v4(), true, input, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("AUTH_SESSION_REQUIRED"));
    assert_eq!(gw.admin().list_providers().await?.len(), 1);
    let credential = gw
        .storage
        .oauth_credentials()
        .get(&original.id)
        .await?
        .unwrap();
    assert!(credential.access_token == "original-access");
    assert!(credential.refresh_token.as_deref() == Some("original-refresh"));
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn logout_provider_oauth_preserves_oauth_mode_and_disconnects_binding() -> anyhow::Result<()>
{
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let provider = gw
        .storage
        .providers()
        .create(oauth_provider_record())
        .await?;
    seed_oauth_credential(&gw, &provider.id, "test-access-token", "test-refresh-token").await?;

    let status = gw.admin().logout_provider_oauth(&provider.id).await?;
    assert_eq!(status.status, "disconnected");

    let updated = gw.admin().get_provider(&provider.id).await?;
    assert_eq!(updated.effective_auth_mode(), "oauth");
    assert!(updated.api_key.is_empty());
    let oauth_cred = gw.storage.oauth_credentials().get(&provider.id).await?;
    assert!(
        oauth_cred.is_none(),
        "oauth credential should be deleted after logout"
    );

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

fn oauth_provider_record() -> CreateProviderRecord {
    CreateProviderRecord {
        name: format!("oauth-provider-{}", Uuid::new_v4()),
        vendor: Some("openai-codex".to_string()),
        protocol: "open-responses".to_string(),
        base_url: CODEX_RUNTIME_URL.to_string(),
        preset_key: Some("openai".to_string()),
        channel: Some("codex".to_string()),
        models_source: Some("catalog".to_string()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".to_string(),
        vendor_options: "{}".into(),
        auth_mode: "oauth".to_string(),
        rpm_limit: None,
        proxy_mode: "none".to_string(),
    }
}

async fn seed_oauth_credential(
    gw: &Gateway,
    provider_id: &str,
    access_token: &str,
    refresh_token: &str,
) -> anyhow::Result<()> {
    gw.storage
        .oauth_credentials()
        .upsert(
            provider_id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".to_string(),
                scheme: "oauth_auth_code_pkce".to_string(),
                access_token: access_token.to_string(),
                refresh_token: Some(refresh_token.to_string()),
                expires_at: Some(FAR_FUTURE_RFC3339.to_string()),
                resource_url: Some(CODEX_RUNTIME_URL.to_string()),
                subject_id: Some("acct_test".to_string()),
                scopes: Some("[\"openid\",\"offline_access\"]".to_string()),
                meta: Some(format!(r#"{{"access_token":"{access_token}"}}"#)),
            },
        )
        .await?;
    Ok(())
}
#[tokio::test]
async fn provider_icon_prefers_embedded_svg_for_provider_and_catalog_identities()
-> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let descriptor = gw.admin().vendor_metadata("openai-codex")?;
    let svg = descriptor
        .icon_svg
        .as_deref()
        .expect("Codex embeds its brand SVG");
    let catalog_id = descriptor
        .catalog_id
        .as_deref()
        .expect("Codex declares a catalog identity");
    let catalog_descriptor = gw.admin().vendor_metadata(catalog_id)?;
    assert!(catalog_descriptor.icon_svg.is_none());
    assert_ne!(descriptor.provider_id, catalog_id);
    seed_catalog_logo(&gw.config.data_dir, &descriptor.provider_id, ICON_TEST_SVG)?;
    seed_catalog_logo(&gw.config.data_dir, catalog_id, ICON_TEST_SVG)?;

    // Exact provider identity wins over a different profile sharing its catalog id.
    for (key, expected) in [
        (descriptor.provider_id.as_str(), svg.as_bytes()),
        (catalog_id, ICON_TEST_SVG),
    ] {
        let icon = gw.provider_icon(key).await?;
        assert_eq!(icon.content_type, "image/svg+xml");
        assert_eq!(icon.body, expected);
    }
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn provider_icon_prefers_embedded_svg_for_a_saved_connection() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;
    let descriptor = gw.admin().vendor_metadata("openai-codex")?;
    let svg = descriptor
        .icon_svg
        .as_deref()
        .expect("Codex embeds its brand SVG");
    let provider = saved_icon_provider(&gw, "openai-codex", "https://icon-test.invalid/v1").await?;
    seed_catalog_logo(&gw.config.data_dir, "openai", ICON_TEST_SVG)?;
    seed_catalog_favicon(
        &gw.config.data_dir,
        "https---icon-test.invalid",
        ICON_TEST_PNG,
    )?;

    let icon = gw.provider_icon(&provider.id).await?;
    assert_eq!(icon.content_type, "image/svg+xml");
    assert_eq!(icon.body, svg.as_bytes());
    assert_ne!(icon.body, ICON_TEST_SVG);
    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}

#[tokio::test]
async fn vendor_plugins_summary_includes_registered_icon_svg() -> anyhow::Result<()> {
    let (data_dir, gw) = build_gateway().await?;
    install_distributed_vendor_plugin(&gw, "openai-codex").await?;

    let plugins = gw.admin().list_vendor_plugins().await?;
    let base = plugins
        .iter()
        .find(|plugin| plugin.vendor_id == "base")
        .expect("base plugin exists");
    let base_svg = base.icon_svg.as_deref().expect("base plugin has icon_svg");
    assert!(base_svg.contains("<svg"), "base icon must be SVG");

    let codex = plugins
        .iter()
        .find(|plugin| plugin.vendor_id == "openai-codex")
        .expect("openai-codex plugin exists");
    let codex_svg = codex
        .icon_svg
        .as_deref()
        .expect("codex plugin has registered icon_svg");
    assert!(codex_svg.contains("<svg"), "codex icon must be SVG");

    gw.shutdown().await;
    drop(gw);
    data_dir.close()?;
    Ok(())
}
